//! Cache local, stage in e política de limpeza.

use crate::cloud_http::{send_game, CloudHttpClient, SendOptions, SendProgress, SendReport};
use crate::config::{CachePolicy, Config};
use crate::manifest::write_manifest;
use crate::perf_log::{PhaseAccum, PhaseTimer};
use crate::{copy_tree, Index, Options, Progress, Report};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Versão do formato do `cache_state.json`.
pub const CACHE_STATE_VERSION: u32 = 1;
/// Nome do arquivo de registro do cache.
pub const CACHE_STATE_FILE: &str = "cache_state.json";
/// Folga de segurança de 1 GB para o stage in.
pub const SPACE_SLACK_BYTES: u64 = 1024 * 1024 * 1024;

/// Estado de uma entrada do cache.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CacheEntryState {
    Staging,
    Ready,
    Uploading,
    LocalOnly,
    /// Jogo novo já enviado e verificado na nuvem, aguardando o usuário confirmar a entrega
    /// na aba Transferências do TeleDisco. Nunca entra no `plan_eviction`.
    HandedOff,
}

/// Uma entrada no registro do cache.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CacheEntry {
    pub id: String,
    pub folder: String,
    pub size_bytes: u64,
    pub state: CacheEntryState,
    pub last_used: u64,
    pub staged_at: u64,
    pub in_use: bool,
    pub pending_saves: bool,
    /// Cópia temporária: o jogo é maior que o teto do cache (ou a política é `none`) e é
    /// apagado do SSD ao fechar, depois do envio dar certo.
    #[serde(default)]
    pub temporary: bool,
}

/// Registro do cache, salvo em `<cache_root>/cache_state.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CacheState {
    pub version: u32,
    pub entries: Vec<CacheEntry>,
}

impl CacheState {
    pub fn empty() -> Self {
        CacheState {
            version: CACHE_STATE_VERSION,
            entries: Vec::new(),
        }
    }
}

/// Erros do cache e do stage in.
#[derive(Debug)]
pub enum CacheError {
    Io(io::Error),
    Corrupt(String),
    GameNotFound(String),
    UnsafePath(String),
    NotEnoughSpace(String),
    JogoMaiorQueOTeto,
    ProtegidosOcupamTudo,
    Invalid(String),
}

impl fmt::Display for CacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CacheError::Io(e) => write!(f, "erro de I/O no cache: {}", e),
            CacheError::Corrupt(m) => write!(f, "{}", m),
            CacheError::GameNotFound(m) => write!(f, "{}", m),
            CacheError::UnsafePath(m) => write!(f, "{}", m),
            CacheError::NotEnoughSpace(m) => write!(f, "{}", m),
            CacheError::JogoMaiorQueOTeto => {
                write!(f, "o jogo é maior que o teto da política limit_gb")
            }
            CacheError::ProtegidosOcupamTudo => {
                write!(f, "os jogos protegidos já ocupam todo o teto do cache")
            }
            CacheError::Invalid(m) => write!(f, "{}", m),
        }
    }
}

impl std::error::Error for CacheError {}

impl From<io::Error> for CacheError {
    fn from(e: io::Error) -> Self {
        CacheError::Io(e)
    }
}

/// Resultado de um stage in.
#[derive(Debug)]
pub struct StageReport {
    pub id: String,
    pub ready: bool,
    pub evicted: Vec<String>,
    pub eviction_errors: Vec<String>,
    pub orphaned: Vec<String>,
    pub report: Report,
}

/// Resultado de um `enforce_policy`.
#[derive(Debug)]
pub struct EnforceReport {
    pub removed: Vec<String>,
    pub errors: Vec<String>,
}

/// Resultado de um `remove_game`.
#[derive(Debug)]
pub struct RemoveReport {
    pub removed: Vec<String>,
    pub errors: Vec<String>,
}
/// Carrega o registro do cache. Arquivo ausente devolve registro vazio.
pub fn load_cache_state(cache_root: &Path) -> Result<CacheState, CacheError> {
    let path = cache_root.join(CACHE_STATE_FILE);
    let content = match fs::read_to_string(&path) {
        Ok(c) => c,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(CacheState::empty()),
        Err(e) => return Err(CacheError::Io(e)),
    };
    let mut state: CacheState = serde_json::from_str(&content).map_err(|e| {
        CacheError::Corrupt(format!(
            "cache_state.json corrompido em {}: {}",
            path.display(),
            e
        ))
    })?;
    // Registros antigos usavam segundos; converte para milissegundos.
    for e in &mut state.entries {
        if e.last_used < 100_000_000_000 {
            e.last_used = e.last_used.saturating_mul(1000);
        }
        if e.staged_at < 100_000_000_000 {
            e.staged_at = e.staged_at.saturating_mul(1000);
        }
    }
    Ok(state)
}

/// Salva o registro do cache de forma atômica.
pub fn save_cache_state(cache_root: &Path, state: &CacheState) -> Result<(), CacheError> {
    let json = serde_json::to_string_pretty(state).map_err(|e| {
        CacheError::Corrupt(format!("não consegui serializar o registro do cache: {}", e))
    })?;
    fs::create_dir_all(cache_root).map_err(CacheError::Io)?;
    let path = cache_root.join(CACHE_STATE_FILE);
    let tmp = cache_root.join(format!("{}.tmp", CACHE_STATE_FILE));
    fs::write(&tmp, json.as_bytes()).map_err(CacheError::Io)?;
    fs::rename(&tmp, &path).map_err(CacheError::Io)?;
    Ok(())
}

/// Espaço livre (em bytes) do disco que contém `path`. `None` fora do Windows.
pub fn free_space_bytes(path: &Path) -> Option<u64> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        let mut free_avail: u64 = 0;
        let mut total: u64 = 0;
        let mut free_total: u64 = 0;
        let ok = unsafe {
            GetDiskFreeSpaceExW(wide.as_ptr(), &mut free_avail, &mut total, &mut free_total)
        };
        if ok != 0 {
            Some(free_avail)
        } else {
            None
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetDiskFreeSpaceExW(
        lpDirectoryName: *const u16,
        lpFreeBytesAvailableToCaller: *mut u64,
        lpTotalNumberOfBytes: *mut u64,
        lpTotalNumberOfFreeBytes: *mut u64,
    ) -> i32;
}

/// Segundos Unix agora.
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Valida que `folder` é um nome de subpasta seguro (sem `..`, separador ou caminho absoluto).
pub fn validate_folder_name(folder: &str) -> Result<(), CacheError> {
    let p = Path::new(folder);
    if p.is_absolute() {
        return Err(CacheError::UnsafePath(format!(
            "caminho absoluto não permitido: '{}'",
            folder
        )));
    }
    let comps: Vec<Component> = p.components().collect();
    if comps.len() != 1 {
        return Err(CacheError::UnsafePath(format!(
            "caminho com separador não permitido: '{}'",
            folder
        )));
    }
    match comps[0] {
        Component::Normal(_) => Ok(()),
        _ => Err(CacheError::UnsafePath(format!("caminho inválido: '{}'", folder))),
    }
}

/// Resolve o caminho de um jogo no cache, garantindo que fica dentro de `cache_root`.
pub fn resolve_cache_path(cache_root: &Path, folder: &str) -> Result<PathBuf, CacheError> {
    validate_folder_name(folder)?;
    fs::create_dir_all(cache_root).map_err(CacheError::Io)?;
    let root = cache_root
        .canonicalize()
        .or_else(|_| std::path::absolute(cache_root))
        .map_err(CacheError::Io)?;
    let target = root.join(folder);
    if target == root {
        return Err(CacheError::UnsafePath(
            "caminho resolve para o próprio cache_root".to_string(),
        ));
    }
    Ok(target)
}
fn is_protected(entry: &CacheEntry, protected_ids: &[String]) -> bool {
    protected_ids.contains(&entry.id)
        || entry.state == CacheEntryState::Staging
        || entry.state == CacheEntryState::Uploading
        || entry.state == CacheEntryState::LocalOnly
        || entry.state == CacheEntryState::HandedOff
        || entry.in_use
        || entry.pending_saves
}

/// Retorna `Some(teto_gb)` quando o jogo não cabe no teto da política `limit_gb`.
pub fn game_exceeds_cache_cap(config: &Config, size_bytes: u64) -> Option<u64> {
    match &config.cache_policy {
        CachePolicy::LimitGb { gb } => {
            let cap = gb.saturating_mul(1024 * 1024 * 1024);
            if size_bytes > cap {
                Some(*gb)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Monta o plano de evicção (lista de ids a apagar) sem tocar no disco.
///
/// `needed_bytes` é o tamanho do jogo que vai entrar. `protected_ids` são ids que
/// nunca entram no plano (além dos que já estão `staging`, `in_use` ou `pending_saves`).
pub fn plan_eviction(
    registry: &CacheState,
    policy: &CachePolicy,
    needed_bytes: u64,
    protected_ids: &[String],
    _now: u64,
) -> Result<Vec<String>, CacheError> {
    match policy {
        CachePolicy::None => Ok(plan_none(registry, protected_ids)),
        CachePolicy::KeepLast { count } => Ok(plan_keep_last(registry, *count, protected_ids)),
        CachePolicy::LimitGb { gb } => plan_limit_gb(registry, *gb, needed_bytes, protected_ids),
    }
}

fn plan_none(registry: &CacheState, protected_ids: &[String]) -> Vec<String> {
    registry
        .entries
        .iter()
        .filter(|e| !is_protected(e, protected_ids))
        .map(|e| e.id.clone())
        .collect()
}

fn plan_keep_last(registry: &CacheState, count: usize, protected_ids: &[String]) -> Vec<String> {
    // Jogos entrando (em `protected_ids` mas ainda fora do registro) já ocupam vaga.
    let registry_ids: HashSet<&str> = registry.entries.iter().map(|e| e.id.as_str()).collect();
    let mut kept: usize = protected_ids
        .iter()
        .filter(|id| !registry_ids.contains(id.as_str()))
        .count();

    let mut sorted: Vec<&CacheEntry> = registry.entries.iter().collect();
    sorted.sort_by(|a, b| {
        b.last_used
            .cmp(&a.last_used)
            .then_with(|| b.staged_at.cmp(&a.staged_at))
            .then_with(|| b.size_bytes.cmp(&a.size_bytes))
    });
    let mut evict = Vec::new();
    for e in sorted {
        if is_protected(e, protected_ids) {
            kept += 1;
        } else if kept < count {
            kept += 1;
        } else {
            evict.push(e.id.clone());
        }
    }
    evict
}

fn plan_limit_gb(
    registry: &CacheState,
    gb: u64,
    needed_bytes: u64,
    protected_ids: &[String],
) -> Result<Vec<String>, CacheError> {
    let cap = gb.saturating_mul(1024 * 1024 * 1024);
    let total: u64 = registry.entries.iter().map(|e| e.size_bytes).sum();
    if total.saturating_add(needed_bytes) <= cap {
        return Ok(Vec::new());
    }

    let mut candidates: Vec<&CacheEntry> = registry
        .entries
        .iter()
        .filter(|e| !is_protected(e, protected_ids))
        .collect();
    candidates.sort_by(|a, b| {
        a.last_used
            .cmp(&b.last_used)
            .then_with(|| a.staged_at.cmp(&b.staged_at))
            .then_with(|| b.size_bytes.cmp(&a.size_bytes))
    });

    let mut evict = Vec::new();
    let mut current = total;
    for e in candidates {
        if current.saturating_add(needed_bytes) <= cap {
            break;
        }
        evict.push(e.id.clone());
        current = current.saturating_sub(e.size_bytes);
    }

    if current.saturating_add(needed_bytes) > cap {
        if needed_bytes > cap {
            return Err(CacheError::JogoMaiorQueOTeto);
        }
        return Err(CacheError::ProtegidosOcupamTudo);
    }
    Ok(evict)
}
/// Soma o tamanho real de todos os arquivos sob `dir` (inclui temporários `.cstage.part`).
pub fn dir_size(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        if let Ok(entries) = fs::read_dir(&d) {
            for e in entries.flatten() {
                if let Ok(ft) = e.file_type() {
                    if ft.is_dir() {
                        stack.push(e.path());
                    } else if ft.is_file() {
                        if let Ok(md) = e.metadata() {
                            total = total.saturating_add(md.len());
                        }
                    }
                }
            }
        }
    }
    total
}

fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if n < 1024 {
        return format!("{} B", n);
    }
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{:.2} {}", value, UNITS[unit])
}

/// Apaga as pastas dos ids e remove do registro. Retorna `(removidos, erros)`.
fn apply_evictions(
    cache_root: &Path,
    registry: &mut CacheState,
    ids: &[String],
) -> (Vec<String>, Vec<String>) {
    let mut removed = Vec::new();
    let mut errors = Vec::new();
    for id in ids {
        let Some(entry) = registry.entries.iter().find(|e| e.id == *id) else {
            continue;
        };
        let folder = entry.folder.clone();
        match resolve_cache_path(cache_root, &folder) {
            Ok(target) => {
                if target.exists() {
                    match fs::remove_dir_all(&target) {
                        Ok(()) => removed.push(id.clone()),
                        Err(e) => errors.push(format!(
                            "não consegui apagar {}: {}",
                            target.display(),
                            e
                        )),
                    }
                } else {
                    removed.push(id.clone());
                }
            }
            Err(e) => errors.push(e.to_string()),
        }
    }
    registry.entries.retain(|e| !removed.contains(&e.id));
    (removed, errors)
}
/// Copia o jogo da biblioteca para o cache, aplicando a política de limpeza.
pub fn stage_in(
    config: &Config,
    index: &Index,
    id: &str,
    cancel: Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(&Progress),
) -> Result<StageReport, CacheError> {
    let game = index
        .games
        .iter()
        .find(|g| g.id == id)
        .ok_or_else(|| CacheError::GameNotFound(format!("jogo '{}' não encontrado no índice", id)))?;

    let cache_root = Path::new(&config.cache_root);
    let library_root = Path::new(&config.library_root);
    // Tempos das gravações de estado somados numa única linha "gravacao_estado".
    let mut state_log = PhaseAccum::start(cache_root, id, "gravacao_estado");

    let scan_phase = PhaseTimer::start(cache_root, id, "varredura");
    fs::create_dir_all(cache_root).map_err(CacheError::Io)?;

    let mut registry = load_cache_state(cache_root)?;

    // Reconciliação: entrada sem pasta no disco sai do registro (com aviso).
    let mut orphaned = Vec::new();
    registry.entries.retain(|e| {
        let exists = resolve_cache_path(cache_root, &e.folder)
            .map(|p| p.is_dir())
            .unwrap_or(false);
        if !exists {
            orphaned.push(e.folder.clone());
        }
        exists
    });
    let t = Instant::now();
    save_cache_state(cache_root, &registry)?;
    state_log.add(t.elapsed());

    // Item 3: se <cache_root>\<folder> já existe no disco mas não está no registro, recusa sem copiar nem apagar nada.
    if !registry
        .entries
        .iter()
        .any(|e| e.id == id || e.folder == game.folder)
    {
        let existing = resolve_cache_path(cache_root, &game.folder)?;
        if existing.exists() {
            return Err(CacheError::Invalid(format!(
                "a pasta '{}' já existe no cache ({}) fora do registro; remova ou mova antes de copiar",
                game.folder,
                existing.display()
            )));
        }
    }
    drop(scan_phase);

    // Espaço livre no disco do cache (se descobrível).
    let space_phase = PhaseTimer::start(cache_root, id, "espaco_livre");
    let needed = game.size_bytes.saturating_add(SPACE_SLACK_BYTES);
    if let Some(free) = free_space_bytes(cache_root) {
        if free < needed {
            return Err(CacheError::NotEnoughSpace(format!(
                "espaço livre insuficiente no disco do cache: {} livres, precisa de {} (tamanho do jogo + 1 GB de folga); use outro disco ou um teto menor",
                human_bytes(free),
                human_bytes(needed)
            )));
        }
    }
    drop(space_phase);

    // Plano de evicção. Jogo maior que o teto (ou política `none`) vira cópia temporária:
    // libera espaço como no modo `none` e é apagado do SSD ao fechar, depois do envio.
    let plan_phase = PhaseTimer::start(cache_root, id, "plano_limpeza");
    let mut temporary = matches!(config.cache_policy, CachePolicy::None);
    let mut protected = vec![id.to_string()];
    protected.extend(
        registry
            .entries
            .iter()
            .filter(|e| {
                e.in_use
                    || e.pending_saves
                    || matches!(
                        e.state,
                        CacheEntryState::Staging
                            | CacheEntryState::Uploading
                            | CacheEntryState::LocalOnly
                            | CacheEntryState::HandedOff
                    )
            })
            .map(|e| e.id.clone()),
    );
    let evict = match plan_eviction(
        &registry,
        &config.cache_policy,
        game.size_bytes,
        &protected,
        unix_now(),
    ) {
        Ok(plan) => plan,
        Err(CacheError::JogoMaiorQueOTeto) => {
            temporary = true;
            plan_eviction(&registry, &CachePolicy::None, 0, &protected, unix_now())?
        }
        Err(e) => return Err(e),
    };

    // Aplica o plano.
    let (removed, eviction_errors) = apply_evictions(cache_root, &mut registry, &evict);
    let t = Instant::now();
    save_cache_state(cache_root, &registry)?;
    state_log.add(t.elapsed());
    drop(plan_phase);

    // Entrada `handed_off` (entregue ao TeleDisco, aguardando o usuário confirmar) não sai
    // desse estado por stage_in/preload/play: o jogo é copiado e sincronizado normalmente,
    // mas continua protegida do plan_eviction e exigindo confirmação para remover do SSD.
    let was_handed_off = registry
        .entries
        .iter()
        .any(|e| (e.id == id || e.folder == game.folder) && e.state == CacheEntryState::HandedOff);

    // Marca staging (ou mantém handed_off) e grava antes de copiar.
    let copy_phase = PhaseTimer::start(cache_root, id, "copia");
    let now = unix_now();
    match registry.entries.iter_mut().find(|e| e.id == id) {
        Some(e) => {
            e.folder = game.folder.clone();
            e.size_bytes = game.size_bytes;
            e.state = if was_handed_off {
                CacheEntryState::HandedOff
            } else {
                CacheEntryState::Staging
            };
            e.last_used = now;
            e.staged_at = now;
            e.in_use = false;
            e.pending_saves = false;
            if !was_handed_off {
                e.temporary = temporary;
            }
        }
        None => {
            registry.entries.push(CacheEntry {
                id: id.to_string(),
                folder: game.folder.clone(),
                size_bytes: game.size_bytes,
                state: CacheEntryState::Staging,
                last_used: now,
                staged_at: now,
                in_use: false,
                pending_saves: false,
                temporary,
            });
        }
    }
    let t = Instant::now();
    save_cache_state(cache_root, &registry)?;
    state_log.add(t.elapsed());

    // Copia.
    let src = library_root.join(&game.folder);
    let dst = cache_root.join(&game.folder);
    let opts = Options {
        threads: config.threads,
        buffer_size: config.buffer_mb.saturating_mul(1024 * 1024),
        mtime_tolerance_secs: 2,
    };
    let report = copy_tree(&src, &dst, &opts, cancel, on_progress).map_err(CacheError::Io)?;
    drop(copy_phase);

    let verify_phase = PhaseTimer::start(cache_root, id, "verificacao");
    let ready = report.failed.is_empty() && !report.cancelled;
    if ready {
        verify_cache_integrity(&src, &dst)?;
        if let Some(e) = registry.entries.iter_mut().find(|e| e.id == id) {
            e.size_bytes = dir_size(&dst);
            e.state = if was_handed_off {
                CacheEntryState::HandedOff
            } else {
                CacheEntryState::Ready
            };
        }
        let t = Instant::now();
        save_cache_state(cache_root, &registry)?;
        state_log.add(t.elapsed());
        // Manifesto da pasta no cache: base para enviar só o que mudar ao fechar o jogo.
        // Falha aqui não invalida a cópia (o manifesto é regravado no próximo stage_in).
        let _ = write_manifest(cache_root, id, &dst);
    }
    drop(verify_phase);

    Ok(StageReport {
        id: id.to_string(),
        ready,
        evicted: removed,
        eviction_errors,
        orphaned,
        report,
    })
}
/// Apaga do cache um jogo marcado como temporário (maior que o teto, ou política `none`).
///
/// Só apaga se o envio já deu certo: a entrada precisa estar sem `pending_saves`, sem
/// `in_use` e fora de `staging`/`uploading`/`local_only`/`handed_off`.
pub fn remove_temporary(config: &Config, id: &str) -> Result<bool, CacheError> {
    let cache_root = Path::new(&config.cache_root);
    fs::create_dir_all(cache_root).map_err(CacheError::Io)?;
    let mut registry = load_cache_state(cache_root)?;
    let removable = registry
        .entries
        .iter()
        .find(|e| e.id == id)
        .map(|e| e.temporary && !is_protected(e, &[]))
        .unwrap_or(false);
    if !removable {
        return Ok(false);
    }
    let (removed, _errors) = apply_evictions(cache_root, &mut registry, &[id.to_string()]);
    save_cache_state(cache_root, &registry)?;
    Ok(!removed.is_empty())
}

/// Confirma a entrega de um jogo `handed_off` no TeleDisco: muda o estado para `ready`.
///
/// Retorna `true` quando a entrada existia em `handed_off` e foi confirmada.
pub fn confirm_handoff(cache_root: &Path, id: &str) -> Result<bool, CacheError> {
    let mut registry = load_cache_state(cache_root)?;
    let mut changed = false;
    if let Some(e) = registry.entries.iter_mut().find(|e| e.id == id) {
        if e.state == CacheEntryState::HandedOff {
            e.state = CacheEntryState::Ready;
            changed = true;
        }
    }
    if changed {
        save_cache_state(cache_root, &registry)?;
    }
    Ok(changed)
}

/// Confere que todo arquivo de `src` existe em `dst` com o mesmo tamanho.
///
/// Arquivos a mais no destino são permitidos (o jogo pode criar saves/arquivos dentro da
/// própria pasta do cache; nada é apagado por causa disso).
pub fn verify_cache_integrity(src: &Path, dst: &Path) -> Result<(), CacheError> {
    let mut src_files = std::collections::HashMap::new();
    collect_file_sizes(src, src, &mut src_files, false).map_err(CacheError::Io)?;
    let mut dst_files = std::collections::HashMap::new();
    collect_file_sizes(dst, dst, &mut dst_files, true).map_err(CacheError::Io)?;

    for (rel, src_size) in &src_files {
        match dst_files.get(rel) {
            None => {
                return Err(CacheError::Invalid(format!(
                    "verificação de integridade falhou: arquivo faltando no cache: {}",
                    rel.display()
                )));
            }
            Some(dst_size) if dst_size != src_size => {
                return Err(CacheError::Invalid(format!(
                    "verificação de integridade falhou: tamanho diferente em {} (origem: {} B, cache: {} B)",
                    rel.display(),
                    src_size,
                    dst_size
                )));
            }
            _ => {}
        }
    }
    Ok(())
}

fn collect_file_sizes(
    root: &Path,
    dir: &Path,
    out: &mut std::collections::HashMap<PathBuf, u64>,
    ignore_part: bool,
) -> io::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_file_sizes(root, &path, out, ignore_part)?;
        } else if meta.is_file() {
            if ignore_part && path.to_string_lossy().ends_with(".cstage.part") {
                continue;
            }
            if let Ok(rel) = path.strip_prefix(root) {
                out.insert(rel.to_path_buf(), meta.len());
            }
        }
    }
    Ok(())
}

/// Aplica a política sem entrada nova (`needed = 0`).
pub fn enforce_policy(config: &Config, protected_ids: &[String]) -> Result<EnforceReport, CacheError> {
    let cache_root = Path::new(&config.cache_root);
    fs::create_dir_all(cache_root).map_err(CacheError::Io)?;
    let mut registry = load_cache_state(cache_root)?;
    let evict = plan_eviction(&registry, &config.cache_policy, 0, protected_ids, unix_now())?;
    let (removed, errors) = apply_evictions(cache_root, &mut registry, &evict);
    save_cache_state(cache_root, &registry)?;
    Ok(EnforceReport { removed, errors })
}

/// Apaga um jogo ao fechar (política `none`), se não estiver protegido.
pub fn apply_after_close(config: &Config, id: &str) -> Result<(), CacheError> {
    let cache_root = Path::new(&config.cache_root);
    fs::create_dir_all(cache_root).map_err(CacheError::Io)?;
    let mut registry = load_cache_state(cache_root)?;
    let evict: Vec<String> = registry
        .entries
        .iter()
        .filter(|e| e.id == id && !is_protected(e, &[]))
        .map(|e| e.id.clone())
        .collect();
    let _ = apply_evictions(cache_root, &mut registry, &evict);
    save_cache_state(cache_root, &registry)?;
    Ok(())
}

/// Remove um jogo do cache manualmente.
pub fn remove_game(config: &Config, id: &str, force: bool) -> Result<RemoveReport, CacheError> {
    let cache_root = Path::new(&config.cache_root);
    fs::create_dir_all(cache_root).map_err(CacheError::Io)?;
    let mut registry = load_cache_state(cache_root)?;
    let entry = registry
        .entries
        .iter()
        .find(|e| e.id == id)
        .cloned()
        .ok_or_else(|| CacheError::GameNotFound(format!("jogo '{}' não está no cache", id)))?;
    if !force && is_protected(&entry, &[]) {
        return Err(CacheError::Invalid(format!(
            "jogo '{}' está staging/em uso/com saves pendentes; use --force para apagar mesmo assim",
            id
        )));
    }
    let (removed, errors) = apply_evictions(cache_root, &mut registry, &[id.to_string()]);
    save_cache_state(cache_root, &registry)?;
    Ok(RemoveReport { removed, errors })
}

/// Lista pastas órfãs (dentro do `cache_root`, sem entrada no registro).
pub fn list_orphans(cache_root: &Path, registry: &CacheState) -> Result<Vec<String>, CacheError> {
    let known: HashSet<String> = registry.entries.iter().map(|e| e.folder.clone()).collect();
    let mut orphans = Vec::new();
    for entry in fs::read_dir(cache_root).map_err(CacheError::Io)? {
        let entry = entry.map_err(CacheError::Io)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == CACHE_STATE_FILE
            || name == format!("{}.tmp", CACHE_STATE_FILE)
            || name.starts_with('.')
        {
            continue;
        }
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) && !known.contains(&name) {
            orphans.push(name);
        }
    }
    Ok(orphans)
}
/// Resultado do envio de um jogo novo do SSD para a nuvem.
#[derive(Debug)]
pub struct UploadReport {
    pub id: String,
    pub folder: String,
    pub completed: bool,
    pub cancelled: bool,
    pub report: Report,
}

/// Lista subpastas diretas de `cache_root` que não estão no `cache_state`,
/// ignorando nomes começando com `.` ou `$`, `System Volume Information` e arquivos `.cstage.part`.
pub fn list_unregistered_cache_folders(
    cache_root: &Path,
    registry: &CacheState,
) -> Result<Vec<String>, CacheError> {
    if !cache_root.is_dir() {
        return Ok(Vec::new());
    }
    let known: HashSet<String> = registry.entries.iter().map(|e| e.folder.clone()).collect();
    let mut found = Vec::new();
    for entry in fs::read_dir(cache_root).map_err(CacheError::Io)? {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == CACHE_STATE_FILE
            || name == format!("{}.tmp", CACHE_STATE_FILE)
            || name.ends_with(".cstage.part")
            || name.starts_with('.')
            || name.starts_with('$')
            || name.eq_ignore_ascii_case("System Volume Information")
        {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        if !known.contains(&name) {
            found.push(name);
        }
    }
    found.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()));
    Ok(found)
}

/// Envia um jogo do SSD (`cache_root/<folder>`) para a nuvem (`library_root/<folder>`).
///
/// Se o jogo ainda não estava registrado (primeira adoção) e `library_root/<folder>` já existe,
/// recusa pedindo para renomear. Registra `uploading` antes de copiar, verifica integridade ao
/// terminar (tentando mais 3 vezes com `retry_delay`) e só então marca `ready`. Em cancelamento
/// ou falha, marca `local_only`.
pub fn upload_new_game_with_retry(
    config: &Config,
    id: &str,
    folder: &str,
    cancel: Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(&Progress),
    retry_delay: std::time::Duration,
) -> Result<UploadReport, CacheError> {
    let cache_root = Path::new(&config.cache_root);
    let library_root = Path::new(&config.library_root);
    // Tempos das gravações de estado somados numa única linha "gravacao_estado".
    let mut state_log = PhaseAccum::start(cache_root, id, "gravacao_estado");
    let scan_phase = PhaseTimer::start(cache_root, id, "varredura");
    let src = resolve_cache_path(cache_root, folder)?;
    if !src.is_dir() {
        return Err(CacheError::GameNotFound(format!(
            "pasta '{}' não encontrada no cache SSD",
            folder
        )));
    }
    if !library_root.is_dir() {
        return Err(CacheError::Invalid(format!(
            "biblioteca não encontrada: {} (a unidade T: está montada?)",
            library_root.display()
        )));
    }

    let dst = library_root.join(folder);
    let mut registry = load_cache_state(cache_root)?;
    let existing_resumable = registry.entries.iter().any(|e| {
        (e.id == id || e.folder == folder)
            && matches!(e.state, CacheEntryState::LocalOnly | CacheEntryState::Uploading)
    });

    if !existing_resumable && dst.exists() {
        return Err(CacheError::Invalid(format!(
            "Já existe uma pasta '{}' na nuvem. Renomeie a pasta no SSD antes de enviar para não mesclar nem sobrescrever.",
            folder
        )));
    }

    let now = unix_now();
    let size = dir_size(&src);
    match registry
        .entries
        .iter_mut()
        .find(|e| e.id == id || e.folder == folder)
    {
        Some(e) => {
            e.id = id.to_string();
            e.folder = folder.to_string();
            e.size_bytes = size;
            e.state = CacheEntryState::Uploading;
            e.last_used = now;
        }
        None => {
            registry.entries.push(CacheEntry {
                id: id.to_string(),
                folder: folder.to_string(),
                size_bytes: size,
                state: CacheEntryState::Uploading,
                last_used: now,
                staged_at: now,
                in_use: false,
                pending_saves: false,
                temporary: false,
            });
        }
    }
    let t = Instant::now();
    save_cache_state(cache_root, &registry)?;
    state_log.add(t.elapsed());
    drop(scan_phase);

    let opts = Options {
        threads: config.threads,
        buffer_size: config.buffer_mb.saturating_mul(1024 * 1024),
        mtime_tolerance_secs: 2,
    };

    let copy_phase = PhaseTimer::start(cache_root, id, "copia");
    let report = match copy_tree(&src, &dst, &opts, Arc::clone(&cancel), on_progress) {
        Ok(r) => r,
        Err(e) => {
            let t = Instant::now();
            set_entry_state(cache_root, id, CacheEntryState::LocalOnly)?;
            state_log.add(t.elapsed());
            return Err(CacheError::Io(e));
        }
    };
    drop(copy_phase);

    let verify_phase = PhaseTimer::start(cache_root, id, "verificacao");
    if report.cancelled || !report.failed.is_empty() {
        let t = Instant::now();
        set_entry_state(cache_root, id, CacheEntryState::LocalOnly)?;
        state_log.add(t.elapsed());
        return Ok(UploadReport {
            id: id.to_string(),
            folder: folder.to_string(),
            completed: false,
            cancelled: report.cancelled,
            report,
        });
    }

    // Verifica integridade (cache -> nuvem), tentando mais 3 vezes com `retry_delay`.
    let mut last_err = None;
    for attempt in 0..4 {
        match verify_cache_integrity(&src, &dst) {
            Ok(()) => {
                last_err = None;
                break;
            }
            Err(e) => {
                last_err = Some(e);
                if attempt < 3 && !retry_delay.is_zero() {
                    if cancel.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    std::thread::sleep(retry_delay);
                }
            }
        }
    }

    if let Some(err) = last_err {
        let t = Instant::now();
        set_entry_state(cache_root, id, CacheEntryState::LocalOnly)?;
        state_log.add(t.elapsed());
        return Err(err);
    }
    drop(verify_phase);

    // Passou na verificação: fica `handed_off` até o usuário confirmar a entrega no TeleDisco.
    {
        let mut registry = load_cache_state(cache_root)?;
        if let Some(e) = registry.entries.iter_mut().find(|e| e.id == id) {
            e.state = CacheEntryState::HandedOff;
            e.pending_saves = false;
            e.in_use = false;
        }
        let t = Instant::now();
        save_cache_state(cache_root, &registry)?;
        state_log.add(t.elapsed());
    }
    Ok(UploadReport {
        id: id.to_string(),
        folder: folder.to_string(),
        completed: true,
        cancelled: false,
        report,
    })
}

/// Versão padrão de `upload_new_game_with_retry` com espera de 30 s entre retentativas de verificação.
pub fn upload_new_game(
    config: &Config,
    id: &str,
    folder: &str,
    cancel: Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(&Progress),
) -> Result<UploadReport, CacheError> {
    upload_new_game_with_retry(
        config,
        id,
        folder,
        cancel,
        on_progress,
        std::time::Duration::from_secs(30),
    )
}

fn set_entry_state(cache_root: &Path, id: &str, new_state: CacheEntryState) -> Result<(), CacheError> {
    let mut registry = load_cache_state(cache_root)?;
    if let Some(e) = registry.entries.iter_mut().find(|e| e.id == id) {
        e.state = new_state;
    }
    save_cache_state(cache_root, &registry)
}

/// Converte entradas `uploading` interrompidas em `local_only` ao abrir o launcher.
pub fn mark_interrupted_uploads_local_only(cache_root: &Path) -> Result<usize, CacheError> {
    let mut registry = load_cache_state(cache_root)?;
    let mut changed = 0usize;
    for entry in &mut registry.entries {
        if entry.state == CacheEntryState::Uploading {
            entry.state = CacheEntryState::LocalOnly;
            changed += 1;
        }
    }
    if changed > 0 {
        save_cache_state(cache_root, &registry)?;
    }
    Ok(changed)
}

/// Envia um jogo novo do cache SSD (`<cache_root>\<folder>`) para a nuvem via `send_game` (WebDAV HTTP).
/// Ao final, se verificado por `PROPFIND`, marca `ready`; senão marca `local_only`.
pub fn upload_new_game_http(
    client: &CloudHttpClient,
    config: &Config,
    id: &str,
    folder: &str,
    confirm_replace: bool,
    only_rels: Option<Vec<PathBuf>>,
    cancel: Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(&SendProgress),
) -> Result<SendReport, CacheError> {
    let cache_root = Path::new(&config.cache_root);
    let library_root = Path::new(&config.library_root);
    let src = resolve_cache_path(cache_root, folder)?;
    if !src.is_dir() {
        return Err(CacheError::GameNotFound(format!(
            "pasta '{}' não encontrada no cache SSD",
            folder
        )));
    }

    let mut registry = load_cache_state(cache_root)?;
    let now = unix_now();
    let size = dir_size(&src);
    match registry
        .entries
        .iter_mut()
        .find(|e| e.id == id || e.folder == folder)
    {
        Some(e) => {
            e.id = id.to_string();
            e.folder = folder.to_string();
            e.size_bytes = size;
            e.state = CacheEntryState::Uploading;
            e.last_used = now;
        }
        None => {
            registry.entries.push(CacheEntry {
                id: id.to_string(),
                folder: folder.to_string(),
                size_bytes: size,
                state: CacheEntryState::Uploading,
                last_used: now,
                staged_at: now,
                in_use: false,
                pending_saves: false,
                temporary: false,
            });
        }
    }
    save_cache_state(cache_root, &registry)?;

    let opts = SendOptions {
        upload_parallel: config.upload_parallel,
        upload_parallel_small: config.upload_parallel_small,
        confirm_replace,
        prevent_sleep: config.prevent_sleep_during_upload,
        cache_root_for_log: Some(cache_root.to_path_buf()),
        game_id_for_log: id.to_string(),
        only_rels,
        ..Default::default()
    };

    match send_game(client, &src, library_root, folder, &opts, cancel, on_progress) {
        Ok(rep) => {
            if rep.verified && !rep.cancelled && rep.failed.is_empty() && !rep.paused_waiting_teledisco
            {
                let _ = write_manifest(cache_root, id, &src);
                set_entry_state(cache_root, id, CacheEntryState::Ready)?;
            } else {
                let _ = set_entry_state(cache_root, id, CacheEntryState::LocalOnly);
            }
            Ok(rep)
        }
        Err(e) => {
            let _ = set_entry_state(cache_root, id, CacheEntryState::LocalOnly);
            Err(CacheError::Invalid(e))
        }
    }
}

/// Pré-carrega um jogo no SSD (`stage_in`) sem executar, recusando em modo `none` e quando o
/// jogo é maior que o teto do cache (seria apagado ao fechar).
pub fn preload_game(
    config: &Config,
    index: &Index,
    id: &str,
    cancel: Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(&Progress),
) -> Result<StageReport, CacheError> {
    if matches!(config.cache_policy, CachePolicy::None) {
        return Err(CacheError::Invalid(
            "No modo sem cache o jogo seria apagado em seguida; mude a política nas Configurações."
                .to_string(),
        ));
    }
    if let Some(game) = index.games.iter().find(|g| g.id == id) {
        if game_exceeds_cache_cap(config, game.size_bytes).is_some() {
            return Err(CacheError::JogoMaiorQueOTeto);
        }
    }
    stage_in(config, index, id, cancel, on_progress)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{Game, INDEX_VERSION};
    use std::sync::atomic::Ordering;

    const GB: u64 = 1024 * 1024 * 1024;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "cloudstage_cache_test_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn entry(id: &str, folder: &str, size: u64, last_used: u64) -> CacheEntry {
        CacheEntry {
            id: id.into(),
            folder: folder.into(),
            size_bytes: size,
            state: CacheEntryState::Ready,
            last_used,
            staged_at: last_used,
            in_use: false,
            pending_saves: false,
            temporary: false,
        }
    }

    fn state(entries: Vec<CacheEntry>) -> CacheState {
        CacheState {
            version: CACHE_STATE_VERSION,
            entries,
        }
    }

    fn write_file(root: &Path, rel: &str, bytes: &[u8]) {
        let p = root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, bytes).unwrap();
    }

    fn make_config(lib: &Path, cache: &Path) -> Config {
        Config::new(lib.display().to_string(), cache.display().to_string())
    }

    fn make_index(lib: &Path, games: &[(&str, u64)]) -> Index {
        Index {
            version: INDEX_VERSION,
            library_root: lib.display().to_string(),
            scanned_at: 0,
            games: games
                .iter()
                .map(|(folder, size)| Game {
                    id: folder.to_string(),
                    folder: folder.to_string(),
                    title: folder.to_string(),
                    size_bytes: *size,
                    file_count: 1,
                    exe_candidates: Vec::new(),
                    exe_auto: None,
                    exe_override: None,
                    save_paths: Vec::new(),
                    cover: None,
                    playtime_secs: 0,
                    max_mtime: None,
                })
                .collect(),
        }
    }

    #[test]
    fn limit_gb_evicts_oldest_first() {
        let s = state(vec![
            entry("a", "A", 4 * GB, 100),
            entry("b", "B", 4 * GB, 200),
            entry("c", "C", 4 * GB, 300),
        ]);
        let evict = plan_eviction(&s, &CachePolicy::LimitGb { gb: 8 }, 4 * GB, &[], 0).unwrap();
        assert_eq!(evict, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn limit_gb_no_evict_if_fits() {
        let s = state(vec![entry("a", "A", 4 * GB, 100)]);
        let evict = plan_eviction(&s, &CachePolicy::LimitGb { gb: 8 }, 4 * GB, &[], 0).unwrap();
        assert!(evict.is_empty());
    }

    #[test]
    fn limit_gb_tie_evicts_larger_first() {
        let s = state(vec![
            entry("small", "S", 2 * GB, 100),
            entry("big", "B", 6 * GB, 100),
        ]);
        let evict = plan_eviction(&s, &CachePolicy::LimitGb { gb: 4 }, 0, &[], 0).unwrap();
        assert_eq!(evict, vec!["big".to_string()]);
    }

    #[test]
    fn limit_gb_skips_protected() {
        let s = state(vec![
            entry("a", "A", 4 * GB, 100),
            entry("p", "P", 4 * GB, 50),
        ]);
        let evict = plan_eviction(
            &s,
            &CachePolicy::LimitGb { gb: 8 },
            4 * GB,
            &["p".to_string()],
            0,
        )
        .unwrap();
        assert_eq!(evict, vec!["a".to_string()]);
    }

    #[test]
    fn limit_gb_game_bigger_than_limit_errors() {
        let s = state(vec![entry("a", "A", 1 * GB, 100)]);
        let err = plan_eviction(&s, &CachePolicy::LimitGb { gb: 8 }, 9 * GB, &[], 0).unwrap_err();
        assert!(matches!(err, CacheError::JogoMaiorQueOTeto));
    }

    #[test]
    fn keep_last_count_1() {
        let s = state(vec![
            entry("old", "O", 1 * GB, 100),
            entry("new", "N", 1 * GB, 200),
        ]);
        let evict = plan_eviction(
            &s,
            &CachePolicy::KeepLast { count: 1 },
            0,
            &["new".to_string()],
            0,
        )
        .unwrap();
        assert_eq!(evict, vec!["old".to_string()]);
    }

    #[test]
    fn keep_last_count_2() {
        let s = state(vec![
            entry("a", "A", 1 * GB, 100),
            entry("b", "B", 1 * GB, 200),
            entry("c", "C", 1 * GB, 300),
        ]);
        let evict = plan_eviction(
            &s,
            &CachePolicy::KeepLast { count: 2 },
            0,
            &["c".to_string()],
            0,
        )
        .unwrap();
        assert_eq!(evict, vec!["a".to_string()]);
    }

    #[test]
    fn keep_last_protected_above_count_no_error() {
        let s = state(vec![
            entry("a", "A", 1 * GB, 100),
            entry("b", "B", 1 * GB, 200),
            entry("p1", "P1", 1 * GB, 50),
            entry("p2", "P2", 1 * GB, 60),
        ]);
        let evict = plan_eviction(
            &s,
            &CachePolicy::KeepLast { count: 1 },
            0,
            &["p1".to_string(), "p2".to_string()],
            0,
        )
        .unwrap();
        assert_eq!(evict, vec!["a".to_string()]);
        assert!(!evict.contains(&"p1".to_string()));
        assert!(!evict.contains(&"p2".to_string()));
    }

    #[test]
    fn none_evicts_other_unprotected() {
        let s = state(vec![
            entry("a", "A", 1 * GB, 100),
            entry("b", "B", 1 * GB, 200),
        ]);
        let evict = plan_eviction(&s, &CachePolicy::None, 0, &["a".to_string()], 0).unwrap();
        assert_eq!(evict, vec!["b".to_string()]);
    }

    #[test]
    fn tie_break_uses_staged_at() {
        let mut older = entry("older", "O", 1 * GB, 1_000_000);
        older.staged_at = 1_000_000;
        let mut newer = entry("newer", "N", 1 * GB, 1_000_000);
        newer.staged_at = 2_000_000;
        let s = state(vec![older, newer]);
        let evict = plan_eviction(&s, &CachePolicy::KeepLast { count: 1 }, 0, &[], 0).unwrap();
        assert_eq!(evict, vec!["older".to_string()]);
    }

    #[test]
    fn stage_in_copies_and_registers_ready() {
        let base = temp_dir("stage_ok");
        let lib = base.join("lib");
        let cache = base.join("cache");
        write_file(&lib, "GameA/data.bin", &[1, 2, 3, 4]);
        write_file(&lib, "GameA/sub/x.txt", b"hello");
        let index = make_index(&lib, &[("GameA", 9)]);
        let config = make_config(&lib, &cache);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut cb = |_p: &Progress| {};
        let rep = stage_in(&config, &index, "GameA", cancel, &mut cb).unwrap();
        assert!(rep.ready);
        assert!(cache.join("GameA").join("data.bin").exists());
        let reg = load_cache_state(&cache).unwrap();
        assert_eq!(reg.entries.len(), 1);
        assert_eq!(reg.entries[0].state, CacheEntryState::Ready);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut cb = |_p: &Progress| {};
        let rep2 = stage_in(&config, &index, "GameA", cancel, &mut cb).unwrap();
        assert!(rep2.ready);
        assert_eq!(rep2.report.copied_files, 0);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn stage_with_eviction_removes_old() {
        let base = temp_dir("stage_evict");
        let lib = base.join("lib");
        let cache = base.join("cache");
        write_file(&lib, "GameA/a.txt", b"a");
        write_file(&lib, "GameB/b.txt", b"b");
        let index = make_index(&lib, &[("GameA", 1), ("GameB", 1)]);
        let mut config = make_config(&lib, &cache);
        config.cache_policy = CachePolicy::KeepLast { count: 1 };
        let cancel = Arc::new(AtomicBool::new(false));
        let mut cb = |_p: &Progress| {};
        stage_in(&config, &index, "GameA", cancel, &mut cb).unwrap();
        assert!(cache.join("GameA").exists());
        let cancel = Arc::new(AtomicBool::new(false));
        let mut cb = |_p: &Progress| {};
        let rep = stage_in(&config, &index, "GameB", cancel, &mut cb).unwrap();
        assert!(rep.ready);
        assert!(rep.evicted.contains(&"GameA".to_string()));
        assert!(!cache.join("GameA").exists());
        let reg = load_cache_state(&cache).unwrap();
        assert_eq!(reg.entries.len(), 1);
        assert_eq!(reg.entries[0].id, "GameB");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn unsafe_folder_refused() {
        assert!(validate_folder_name("..").is_err());
        assert!(validate_folder_name("a/b").is_err());
        assert!(validate_folder_name("C:\\foo").is_err());
        assert!(validate_folder_name("GameA").is_ok());
    }

    #[test]
    fn never_deletes_cache_root_itself() {
        let base = temp_dir("safety_root");
        let cache = base.join("cache");
        fs::create_dir_all(&cache).unwrap();
        assert!(resolve_cache_path(&cache, ".").is_err());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn enforce_never_deletes_orphan() {
        let base = temp_dir("orphan");
        let lib = base.join("lib");
        let cache = base.join("cache");
        fs::create_dir_all(&lib).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(cache.join("Orphan")).unwrap();
        let config = make_config(&lib, &cache);
        let orphans = list_orphans(&cache, &CacheState::empty()).unwrap();
        assert_eq!(orphans, vec!["Orphan".to_string()]);
        let rep = enforce_policy(&config, &[]).unwrap();
        assert!(rep.removed.is_empty());
        assert!(cache.join("Orphan").exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn registry_entry_without_folder_removed() {
        let base = temp_dir("gone");
        let lib = base.join("lib");
        let cache = base.join("cache");
        write_file(&lib, "GameA/a.txt", b"a");
        let index = make_index(&lib, &[("GameA", 1)]);
        let config = make_config(&lib, &cache);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut cb = |_p: &Progress| {};
        stage_in(&config, &index, "GameA", cancel, &mut cb).unwrap();
        fs::remove_dir_all(cache.join("GameA")).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut cb = |_p: &Progress| {};
        let rep = stage_in(&config, &index, "GameA", cancel, &mut cb).unwrap();
        assert!(rep.ready);
        assert!(rep.orphaned.contains(&"GameA".to_string()));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn stage_interrupted_leaves_staging() {
        let base = temp_dir("stage_cancel");
        let lib = base.join("lib");
        let cache = base.join("cache");
        let big = vec![0u8; 32 * 1024 * 1024];
        fs::create_dir_all(lib.join("GameA")).unwrap();
        fs::write(lib.join("GameA").join("big.bin"), &big).unwrap();
        let index = make_index(&lib, &[("GameA", (32 * 1024 * 1024) as u64)]);
        let mut config = make_config(&lib, &cache);
        config.threads = 1;
        config.buffer_mb = 1;
        let cancel = Arc::new(AtomicBool::new(false));
        let c2 = Arc::clone(&cancel);
        let probe = cache.join("GameA").join("big.bin.cstage.part");
        let watcher = std::thread::spawn(move || loop {
            if let Ok(md) = fs::metadata(&probe) {
                if md.len() > 0 {
                    c2.store(true, Ordering::SeqCst);
                    break;
                }
            }
            std::thread::yield_now();
        });
        let mut cb = |_p: &Progress| {};
        let rep = stage_in(&config, &index, "GameA", cancel, &mut cb).unwrap();
        let _ = watcher.join();
        assert!(!rep.ready);
        let reg = load_cache_state(&cache).unwrap();
        assert_eq!(reg.entries[0].state, CacheEntryState::Staging);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut cb = |_p: &Progress| {};
        let rep2 = stage_in(&config, &index, "GameA", cancel, &mut cb).unwrap();
        assert!(rep2.ready);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn stage_refuses_existing_unregistered_folder() {
        let base = temp_dir("unreg");
        let lib = base.join("lib");
        let cache = base.join("cache");
        fs::create_dir_all(lib.join("GameA")).unwrap();
        fs::write(lib.join("GameA").join("game.bin"), b"cloud").unwrap();
        fs::create_dir_all(cache.join("GameA")).unwrap();
        fs::write(cache.join("GameA").join("manual.txt"), b"keep").unwrap();

        let index = make_index(&lib, &[("GameA", 5)]);
        let config = make_config(&lib, &cache);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut cb = |_p: &Progress| {};
        let err = stage_in(&config, &index, "GameA", cancel, &mut cb).unwrap_err();
        assert!(matches!(err, CacheError::Invalid(_)));
        assert_eq!(fs::read(cache.join("GameA").join("manual.txt")).unwrap(), b"keep");
        assert!(!cache.join("GameA").join("game.bin").exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn verify_integrity_detects_missing_file_and_size_mismatch() {
        let base = temp_dir("integrity");
        let src = base.join("src");
        let dst = base.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("a.bin"), b"12345").unwrap();
        fs::write(src.join("b.bin"), b"abc").unwrap();

        // Arquivo faltando em dst
        fs::write(dst.join("a.bin"), b"12345").unwrap();
        let err_missing = verify_cache_integrity(&src, &dst).unwrap_err();
        assert!(matches!(err_missing, CacheError::Invalid(_)));

        // Tamanho diferente em dst
        fs::write(dst.join("b.bin"), b"ab").unwrap();
        let err_size = verify_cache_integrity(&src, &dst).unwrap_err();
        assert!(matches!(err_size, CacheError::Invalid(_)));

        // Tudo igual -> ok
        fs::write(dst.join("b.bin"), b"abc").unwrap();
        verify_cache_integrity(&src, &dst).unwrap();
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn list_unregistered_cache_folders_ignores_dot_dollar_and_registered() {
        let base = temp_dir("unreg_list");
        let cache = base.join("cache");
        fs::create_dir_all(cache.join(".hidden")).unwrap();
        fs::create_dir_all(cache.join("$RECYCLE.BIN")).unwrap();
        fs::create_dir_all(cache.join("RegisteredGame")).unwrap();
        fs::create_dir_all(cache.join("NewLocalGame")).unwrap();
        fs::write(cache.join("temp.cstage.part"), b"x").unwrap();

        let reg = state(vec![entry("reg", "RegisteredGame", 10, 100)]);
        let found = list_unregistered_cache_folders(&cache, &reg).unwrap();
        assert_eq!(found, vec!["NewLocalGame".to_string()]);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn upload_new_game_refuses_existing_cloud_folder() {
        let base = temp_dir("upload_exists");
        let lib = base.join("lib");
        let cache = base.join("cache");
        write_file(&lib, "GameA/old.txt", b"cloud");
        write_file(&cache, "GameA/new.txt", b"local");

        let config = make_config(&lib, &cache);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut cb = |_p: &Progress| {};
        let err = upload_new_game_with_retry(
            &config,
            "game-a",
            "GameA",
            cancel,
            &mut cb,
            std::time::Duration::ZERO,
        )
        .unwrap_err();
        assert!(matches!(err, CacheError::Invalid(_)));
        assert_eq!(fs::read(lib.join("GameA").join("old.txt")).unwrap(), b"cloud");
        assert!(!lib.join("GameA").join("new.txt").exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn upload_new_game_copies_verifies_and_marks_handed_off() {
        let base = temp_dir("upload_ok");
        let lib = base.join("lib");
        let cache = base.join("cache");
        fs::create_dir_all(&lib).unwrap();
        write_file(&cache, "LocalGame/game.exe", b"MZ");
        write_file(&cache, "LocalGame/data.bin", b"123456");

        let config = make_config(&lib, &cache);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut cb = |_p: &Progress| {};
        let rep = upload_new_game_with_retry(
            &config,
            "local-game",
            "LocalGame",
            cancel,
            &mut cb,
            std::time::Duration::ZERO,
        )
        .unwrap();
        assert!(rep.completed);
        assert!(lib.join("LocalGame").join("game.exe").is_file());
        assert!(lib.join("LocalGame").join("data.bin").is_file());
        let reg = load_cache_state(&cache).unwrap();
        assert_eq!(reg.entries[0].state, CacheEntryState::HandedOff);
        assert!(reg.entries[0].last_used > 0);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn upload_cancelled_marks_local_only_and_protects_from_eviction() {
        let base = temp_dir("upload_cancel");
        let lib = base.join("lib");
        let cache = base.join("cache");
        fs::create_dir_all(&lib).unwrap();
        write_file(&cache, "LocalGame/a.bin", b"12345");

        let config = make_config(&lib, &cache);
        let cancel = Arc::new(AtomicBool::new(true));
        let mut cb = |_p: &Progress| {};
        let rep = upload_new_game_with_retry(
            &config,
            "local-game",
            "LocalGame",
            cancel,
            &mut cb,
            std::time::Duration::ZERO,
        )
        .unwrap();
        assert!(!rep.completed);
        assert!(rep.cancelled);

        let reg = load_cache_state(&cache).unwrap();
        assert_eq!(reg.entries[0].state, CacheEntryState::LocalOnly);

        let evict = plan_eviction(&reg, &CachePolicy::None, 0, &[], 1000).unwrap();
        assert!(evict.is_empty(), "local_only nunca pode entrar no plan_eviction");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn lru_eviction_uses_last_used_not_playtime() {
        // Jogo com muito tempo jogado aberto há mais tempo (last_used = 100)
        // deve sair antes de jogo com pouco tempo jogado aberto ontem (last_used = 900).
        let old_high_playtime = entry("old-heavy", "OldHeavy", 3 * GB, 100);
        let recent_low_playtime = entry("recent-light", "RecentLight", 3 * GB, 900);
        let reg = state(vec![recent_low_playtime, old_high_playtime]);

        let evict = plan_eviction(
            &reg,
            &CachePolicy::LimitGb { gb: 5 },
            0,
            &[],
            1000,
        )
        .unwrap();
        assert_eq!(evict, vec!["old-heavy".to_string()]);
    }

    #[test]
    fn preload_game_copies_and_marks_ready_with_last_used_without_running() {
        let base = temp_dir("preload_ok");
        let lib = base.join("lib");
        let cache = base.join("cache");
        write_file(&lib, "GameA/game.exe", b"MZ");
        write_file(&lib, "GameA/data.bin", b"hello");

        let index = make_index(&lib, &[("GameA", 7)]);
        let config = make_config(&lib, &cache);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut cb = |_p: &Progress| {};
        let rep = preload_game(&config, &index, "GameA", cancel, &mut cb).unwrap();
        assert!(rep.ready);
        assert!(cache.join("GameA").join("game.exe").is_file());
        let reg = load_cache_state(&cache).unwrap();
        assert_eq!(reg.entries[0].state, CacheEntryState::Ready);
        assert!(reg.entries[0].last_used > 0);
        assert!(!reg.entries[0].in_use);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn preload_game_refused_in_none_mode() {
        let base = temp_dir("preload_none");
        let lib = base.join("lib");
        let cache = base.join("cache");
        write_file(&lib, "GameA/a.bin", b"x");
        let index = make_index(&lib, &[("GameA", 1)]);
        let mut config = make_config(&lib, &cache);
        config.cache_policy = CachePolicy::None;

        let cancel = Arc::new(AtomicBool::new(false));
        let mut cb = |_p: &Progress| {};
        let err = preload_game(&config, &index, "GameA", cancel, &mut cb).unwrap_err();
        assert!(matches!(err, CacheError::Invalid(_)));
        assert!(!cache.join("GameA").exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn preload_game_over_limit_evicts_nothing() {
        let base = temp_dir("preload_limit");
        let lib = base.join("lib");
        let cache = base.join("cache");
        write_file(&lib, "SmallGame/a.bin", b"x");
        write_file(&lib, "HugeGame/h.bin", b"y");

        let index = make_index(&lib, &[("SmallGame", 10), ("HugeGame", 5 * GB)]);
        let mut config = make_config(&lib, &cache);
        config.cache_policy = CachePolicy::LimitGb { gb: 2 };

        let cancel = Arc::new(AtomicBool::new(false));
        let mut cb = |_p: &Progress| {};
        preload_game(&config, &index, "SmallGame", cancel, &mut cb).unwrap();

        let cancel2 = Arc::new(AtomicBool::new(false));
        let mut cb2 = |_p: &Progress| {};
        let err = preload_game(&config, &index, "HugeGame", cancel2, &mut cb2).unwrap_err();
        assert!(matches!(err, CacheError::JogoMaiorQueOTeto));
        assert!(cache.join("SmallGame").exists(), "não deve apagar nada ao falhar por teto");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn dir_size_sums_all_files_including_part() {
        let base = temp_dir("dirsize");
        write_file(&base, "GameA/data.bin", &vec![0u8; 1000]);
        write_file(&base, "GameA/sub/x.txt", b"hello");
        write_file(&base, "GameA/big.bin.cstage.part", &vec![0u8; 400]);
        write_file(&base, "GameB/other.bin", &vec![0u8; 200]);
        assert_eq!(dir_size(&base), 1000 + 5 + 400 + 200);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn handed_off_never_enters_plan_eviction_and_can_be_confirmed() {
        let base = temp_dir("handed_off");
        let cache = base.join("cache");
        fs::create_dir_all(cache.join("GameH")).unwrap();
        let mut handed = entry("handed", "GameH", 4 * GB, 50);
        handed.state = CacheEntryState::HandedOff;
        let reg = state(vec![handed, entry("other", "Other", 4 * GB, 900)]);

        // Nunca entra no plano, em nenhuma política.
        let evict_none = plan_eviction(&reg, &CachePolicy::None, 0, &[], 1000).unwrap();
        assert_eq!(evict_none, vec!["other".to_string()]);
        let evict_lru = plan_eviction(&reg, &CachePolicy::LimitGb { gb: 8 }, 4 * GB, &[], 1000).unwrap();
        assert_eq!(evict_lru, vec!["other".to_string()]);
        let evict_keep = plan_eviction(&reg, &CachePolicy::KeepLast { count: 1 }, 0, &[], 1000).unwrap();
        assert!(!evict_keep.contains(&"handed".to_string()));

        // O estado sobrevive a reiniciar o app (serializa e volta do disco).
        save_cache_state(&cache, &reg).unwrap();
        let reloaded = load_cache_state(&cache).unwrap();
        assert_eq!(reloaded.entries[0].state, CacheEntryState::HandedOff);

        // Remover sem force é recusado; confirmar volta para ready.
        let config = Config::new(base.join("lib").display().to_string(), cache.display().to_string());
        assert!(remove_game(&config, "handed", false).is_err());
        assert!(confirm_handoff(&cache, "handed").unwrap());
        let after = load_cache_state(&cache).unwrap();
        assert_eq!(after.entries[0].state, CacheEntryState::Ready);
        assert!(!confirm_handoff(&cache, "handed").unwrap());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn stage_in_and_preload_keep_handed_off_state_and_protection() {
        let base = temp_dir("handed_stage");
        let lib = base.join("lib");
        let cache = base.join("cache");
        write_file(&lib, "GameA/game.exe", b"MZ");
        write_file(&lib, "GameA/data.bin", b"hello");
        let index = make_index(&lib, &[("GameA", 7)]);
        let config = make_config(&lib, &cache);

        let cancel = Arc::new(AtomicBool::new(false));
        let mut cb = |_p: &Progress| {};
        stage_in(&config, &index, "GameA", cancel, &mut cb).unwrap();

        // Simula o envio verificado: entrada handed_off aguardando confirmação.
        let mut reg = load_cache_state(&cache).unwrap();
        reg.entries[0].state = CacheEntryState::HandedOff;
        save_cache_state(&cache, &reg).unwrap();

        // Pré-carregar (stage_in por dentro) não tira do handed_off.
        let cancel = Arc::new(AtomicBool::new(false));
        let mut cb = |_p: &Progress| {};
        let rep = preload_game(&config, &index, "GameA", cancel, &mut cb).unwrap();
        assert!(rep.ready);
        let reg = load_cache_state(&cache).unwrap();
        assert_eq!(reg.entries.len(), 1);
        assert_eq!(reg.entries[0].state, CacheEntryState::HandedOff);

        // stage_in direto também mantém, mesmo recopiando um arquivo alterado.
        write_file(&lib, "GameA/data.bin", b"hello alterado");
        let cancel = Arc::new(AtomicBool::new(false));
        let mut cb = |_p: &Progress| {};
        let rep = stage_in(&config, &index, "GameA", cancel, &mut cb).unwrap();
        assert!(rep.ready);
        let reg = load_cache_state(&cache).unwrap();
        assert_eq!(reg.entries.len(), 1);
        assert_eq!(reg.entries[0].state, CacheEntryState::HandedOff);

        // Continua protegido: fora do plan_eviction e remover exige force.
        let evict = plan_eviction(&reg, &CachePolicy::None, 0, &[], 1000).unwrap();
        assert!(
            !evict.contains(&"GameA".to_string()),
            "handed_off não pode entrar no plan_eviction: {:?}",
            evict
        );
        let evict_limit = plan_eviction(&reg, &CachePolicy::LimitGb { gb: 0 }, 0, &[], 1000);
        assert!(
            evict_limit.is_err()
                || !evict_limit.unwrap().contains(&"GameA".to_string()),
            "handed_off não pode entrar no plano limit_gb"
        );
        assert!(remove_game(&config, "GameA", false).is_err());

        // Só "Confirmar envio concluído" muda para ready.
        assert!(confirm_handoff(&cache, "GameA").unwrap());
        assert_eq!(
            load_cache_state(&cache).unwrap().entries[0].state,
            CacheEntryState::Ready
        );
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn stage_in_game_bigger_than_cap_marks_temporary_and_succeeds() {
        let base = temp_dir("stage_oversize");
        let lib = base.join("lib");
        let cache = base.join("cache");
        write_file(&lib, "HugeGame/game.exe", b"MZ");
        write_file(&lib, "HugeGame/data.bin", b"12345");
        let index = make_index(&lib, &[("HugeGame", GB + 1)]);
        let mut config = make_config(&lib, &cache);
        config.cache_policy = CachePolicy::LimitGb { gb: 1 };

        let cancel = Arc::new(AtomicBool::new(false));
        let mut cb = |_p: &Progress| {};
        let rep = stage_in(&config, &index, "HugeGame", cancel, &mut cb).unwrap();
        assert!(rep.ready, "jogo maior que o teto deve ser copiado mesmo assim");
        assert!(cache.join("HugeGame").join("game.exe").is_file());
        let reg = load_cache_state(&cache).unwrap();
        assert_eq!(reg.entries.len(), 1);
        assert_eq!(reg.entries[0].state, CacheEntryState::Ready);
        assert!(reg.entries[0].temporary, "entrada deve ficar marcada como temporária");
        // O manifesto foi gravado no stage_in.
        assert!(crate::manifest::manifest_path(&cache, "HugeGame").is_file());
        fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn stage_in_refuses_when_disk_space_is_insufficient() {
        let base = temp_dir("stage_nospace");
        let lib = base.join("lib");
        let cache = base.join("cache");
        write_file(&lib, "Giant/game.exe", b"MZ");
        // 8 TB no índice: espaço livre exigido (tamanho + 1 GB) nunca cabe.
        let index = make_index(&lib, &[("Giant", 8 * 1024 * GB)]);
        let config = make_config(&lib, &cache);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut cb = |_p: &Progress| {};
        let err = stage_in(&config, &index, "Giant", cancel, &mut cb).unwrap_err();
        assert!(
            matches!(err, CacheError::NotEnoughSpace(_)),
            "erro deveria ser espaço insuficiente: {}",
            err
        );
        assert!(!cache.join("Giant").exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn remove_temporary_requires_no_pending_and_not_in_use() {
        let base = temp_dir("remove_temp");
        let cache = base.join("cache");
        fs::create_dir_all(cache.join("GameT")).unwrap();
        let config = Config::new(base.join("lib").display().to_string(), cache.display().to_string());

        let mut temp = entry("temp", "GameT", 10, 100);
        temp.temporary = true;
        temp.pending_saves = true;
        save_cache_state(&cache, &state(vec![temp.clone()])).unwrap();
        assert!(
            !remove_temporary(&config, "temp").unwrap(),
            "com saves pendentes não pode apagar"
        );
        assert!(cache.join("GameT").exists());

        temp.pending_saves = false;
        temp.in_use = true;
        save_cache_state(&cache, &state(vec![temp.clone()])).unwrap();
        assert!(!remove_temporary(&config, "temp").unwrap());
        assert!(cache.join("GameT").exists());

        temp.in_use = false;
        save_cache_state(&cache, &state(vec![temp])).unwrap();
        assert!(remove_temporary(&config, "temp").unwrap());
        assert!(!cache.join("GameT").exists());
        assert!(load_cache_state(&cache).unwrap().entries.is_empty());
        fs::remove_dir_all(&base).unwrap();
    }
}


