//! Cache local, stage in e política de limpeza.

use crate::config::{CachePolicy, Config};
use crate::{copy_tree, Index, Options, Progress, Report};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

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
        || entry.in_use
        || entry.pending_saves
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
fn dir_size(dir: &Path) -> u64 {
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
    save_cache_state(cache_root, &registry)?;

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

    // Espaço livre no disco do cache (se descobrível).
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

    // Plano de evicção.
    let mut protected = vec![id.to_string()];
    protected.extend(
        registry
            .entries
            .iter()
            .filter(|e| e.in_use || e.pending_saves || e.state == CacheEntryState::Staging)
            .map(|e| e.id.clone()),
    );
    let evict = plan_eviction(
        &registry,
        &config.cache_policy,
        game.size_bytes,
        &protected,
        unix_now(),
    )?;

    // Aplica o plano.
    let (removed, eviction_errors) = apply_evictions(cache_root, &mut registry, &evict);
    save_cache_state(cache_root, &registry)?;

    // Marca staging e grava antes de copiar.
    let now = unix_now();
    match registry.entries.iter_mut().find(|e| e.id == id) {
        Some(e) => {
            e.folder = game.folder.clone();
            e.size_bytes = game.size_bytes;
            e.state = CacheEntryState::Staging;
            e.last_used = now;
            e.staged_at = now;
            e.in_use = false;
            e.pending_saves = false;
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
            });
        }
    }
    save_cache_state(cache_root, &registry)?;

    // Copia.
    let src = library_root.join(&game.folder);
    let dst = cache_root.join(&game.folder);
    let opts = Options {
        threads: config.threads,
        buffer_size: config.buffer_mb.saturating_mul(1024 * 1024),
        mtime_tolerance_secs: 2,
    };
    let report = copy_tree(&src, &dst, &opts, cancel, on_progress).map_err(CacheError::Io)?;

    let ready = report.failed.is_empty() && !report.cancelled;
    if ready {
        verify_cache_integrity(&src, &dst)?;
        if let Some(e) = registry.entries.iter_mut().find(|e| e.id == id) {
            e.size_bytes = dir_size(&dst);
            e.state = CacheEntryState::Ready;
        }
        save_cache_state(cache_root, &registry)?;
    }

    Ok(StageReport {
        id: id.to_string(),
        ready,
        evicted: removed,
        eviction_errors,
        orphaned,
        report,
    })
}
/// Compara número de arquivos e tamanho de cada arquivo entre `src` e `dst`.
pub fn verify_cache_integrity(src: &Path, dst: &Path) -> Result<(), CacheError> {
    let mut src_files = std::collections::HashMap::new();
    collect_file_sizes(src, src, &mut src_files, false).map_err(CacheError::Io)?;
    let mut dst_files = std::collections::HashMap::new();
    collect_file_sizes(dst, dst, &mut dst_files, true).map_err(CacheError::Io)?;

    if src_files.len() != dst_files.len() {
        return Err(CacheError::Invalid(format!(
            "verificação de integridade falhou: número de arquivos diverge (origem: {}, cache: {})",
            src_files.len(),
            dst_files.len()
        )));
    }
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
        if name == CACHE_STATE_FILE || name == format!("{}.tmp", CACHE_STATE_FILE) {
            continue;
        }
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) && !known.contains(&name) {
            orphans.push(name);
        }
    }
    Ok(orphans)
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
}








