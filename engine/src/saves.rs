//! Saves: sincronização nuvem <-> cache e caminhos externos do usuário.

use crate::cloud_http::{sync_tree_http, CloudHttpClient};
use crate::config::Config;
use crate::index::Index;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

/// Tolerância de mtime na comparação (2 s).
const MTIME_TOLERANCE_SECS: u64 = 2;
/// Subpasta do `library_root` onde ficam os saves externos do usuário.
pub const CLOUD_SAVES_DIR: &str = "_CloudStageSaves";
/// Pastas reconhecidas automaticamente como saves (minúsculas).
pub const AUTO_SAVE_DIR_NAMES: [&str; 5] = ["savegame", "saves", "saved", "profile", "userdata"];

/// Erros de saves.
#[derive(Debug)]
pub enum SaveError {
    Invalid(String),
    Io(io::Error),
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SaveError::Invalid(m) => write!(f, "{}", m),
            SaveError::Io(e) => write!(f, "erro de I/O em saves: {}", e),
        }
    }
}

impl std::error::Error for SaveError {}

impl From<io::Error> for SaveError {
    fn from(e: io::Error) -> Self {
        SaveError::Io(e)
    }
}

/// Resultado de uma sincronização.
#[derive(Debug, Default)]
pub struct SyncReport {
    pub copied: u64,
    pub skipped: u64,
    /// Bytes efetivamente copiados (soma dos arquivos copiados).
    pub bytes: u64,
    pub conflicts: Vec<String>,
    pub errors: Vec<String>,
}

impl SyncReport {
    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty()
    }

    pub fn merge(&mut self, other: SyncReport) {
        self.copied += other.copied;
        self.skipped += other.skipped;
        self.bytes += other.bytes;
        self.conflicts.extend(other.conflicts);
        self.errors.extend(other.errors);
    }
}

enum SyncAction {
    Copied,
    Skipped,
    Conflict,
    Error(String),
}

/// Copia de `origem` para `destino` apenas os arquivos que faltam ou que são mais
/// novos na origem (tolerância de 2 s). Nunca apaga nada no destino nem sobrescreve
/// um arquivo mais novo (isso vira conflito).
pub fn sync_newer(src: &Path, dst: &Path, cancel: &AtomicBool) -> SyncReport {
    let mut report = SyncReport::default();
    if !src.is_dir() {
        return report;
    }
    let _ = fs::create_dir_all(dst);
    walk_sync(src, src, dst, cancel, &mut report);
    report
}

fn walk_sync(
    src_dir: &Path,
    src_root: &Path,
    dst_root: &Path,
    cancel: &AtomicBool,
    report: &mut SyncReport,
) {
    if cancel.load(Ordering::SeqCst) {
        return;
    }
    let entries = match fs::read_dir(src_dir) {
        Ok(e) => e,
        Err(e) => {
            report
                .errors
                .push(format!("não consegui ler {}: {}", src_dir.display(), e));
            return;
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let rel = match path.strip_prefix(src_root) {
            Ok(r) => r.to_path_buf(),
            Err(_) => continue,
        };
        let dst_path = dst_root.join(&rel);
        if meta.is_dir() {
            if let Err(e) = fs::create_dir_all(&dst_path) {
                report
                    .errors
                    .push(format!("não consegui criar {}: {}", dst_path.display(), e));
            }
            walk_sync(&path, src_root, dst_root, cancel, report);
        } else if meta.is_file() {
            let action = sync_one_file(&path, &dst_path, &meta, cancel);
            match action {
                SyncAction::Copied => {
                    report.copied += 1;
                    report.bytes = report.bytes.saturating_add(meta.len());
                }
                SyncAction::Skipped => report.skipped += 1,
                SyncAction::Conflict => report.conflicts.push(rel.to_string_lossy().into_owned()),
                SyncAction::Error(e) => report.errors.push(e),
            }
        }
    }
}

/// Sincroniza apenas os arquivos relativos listados em `rels`, com as mesmas regras do
/// `sync_newer`: copia os que faltam ou que são mais novos na origem, nunca apaga nada no
/// destino, nunca sobrescreve um arquivo mais novo (vira conflito) e escreve de forma atômica.
/// Como os `rels` vêm do manifesto (já sabemos que mudaram no cache), a tolerância de 2 s de
/// mtime não pula a cópia; só a nuvem mais nova vira conflito.
pub fn sync_newer_selected(
    src_root: &Path,
    dst_root: &Path,
    rels: &[PathBuf],
    cancel: &AtomicBool,
) -> SyncReport {
    let mut report = SyncReport::default();
    if !src_root.is_dir() {
        report.errors.push(format!(
            "pasta de origem não encontrada: {}",
            src_root.display()
        ));
        return report;
    }
    if let Err(e) = fs::create_dir_all(dst_root) {
        report
            .errors
            .push(format!("não consegui criar {}: {}", dst_root.display(), e));
        return report;
    }
    for rel in rels {
        if cancel.load(Ordering::SeqCst) {
            report.errors.push("sincronização cancelada".to_string());
            break;
        }
        let src = src_root.join(rel);
        let meta = match fs::symlink_metadata(&src) {
            Ok(m) if m.is_file() => m,
            _ => continue,
        };
        let dst = dst_root.join(rel);
        if let Some(parent) = dst.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                report
                    .errors
                    .push(format!("não consegui criar {}: {}", parent.display(), e));
                continue;
            }
        }
        match sync_one_changed(&src, &dst, &meta, cancel) {
            SyncAction::Copied => {
                report.copied += 1;
                report.bytes = report.bytes.saturating_add(meta.len());
            }
            SyncAction::Skipped => report.skipped += 1,
            SyncAction::Conflict => report
                .conflicts
                .push(rel.to_string_lossy().replace('\\', "/")),
            SyncAction::Error(e) => report.errors.push(e),
        }
    }
    report
}

/// Envia um arquivo que o manifesto já apontou como novo/alterado no cache.
///
/// Mesmas regras do `sync_newer` (nunca sobrescreve arquivo mais novo na nuvem, nunca apaga,
/// escrita atômica), mas sem a tolerância de 2 s de mtime: o arquivo já veio do manifesto,
/// então só vira conflito quando a cópia da nuvem é mais nova além da tolerância.
fn sync_one_changed(
    src: &Path,
    dst: &Path,
    src_meta: &fs::Metadata,
    cancel: &AtomicBool,
) -> SyncAction {
    match fs::metadata(dst) {
        Err(_) => match copy_file(src, dst, cancel) {
            Ok(()) => SyncAction::Copied,
            Err(e) => SyncAction::Error(format!("{}: {}", src.display(), e)),
        },
        Ok(dst_meta) => {
            let sm = src_meta.modified().ok();
            let dm = dst_meta.modified().ok();
            let cloud_newer = match (sm, dm) {
                (Some(sm), Some(dm)) => {
                    mtime_diff(sm, dm).as_secs() > MTIME_TOLERANCE_SECS && dm > sm
                }
                _ => false,
            };
            if cloud_newer {
                SyncAction::Conflict
            } else {
                match copy_file(src, dst, cancel) {
                    Ok(()) => SyncAction::Copied,
                    Err(e) => SyncAction::Error(format!("{}: {}", src.display(), e)),
                }
            }
        }
    }
}

fn sync_one_file(src: &Path, dst: &Path, src_meta: &fs::Metadata, cancel: &AtomicBool) -> SyncAction {
    match fs::metadata(dst) {
        Err(_) => match copy_file(src, dst, cancel) {
            Ok(()) => SyncAction::Copied,
            Err(e) => SyncAction::Error(format!("{}: {}", src.display(), e)),
        },
        Ok(dst_meta) => {
            let sm = src_meta.modified().ok();
            let dm = dst_meta.modified().ok();
            match (sm, dm) {
                (Some(sm), Some(dm)) => {
                    let diff = mtime_diff(sm, dm);
                    if diff.as_secs() <= MTIME_TOLERANCE_SECS {
                        SyncAction::Skipped
                    } else if sm > dm {
                        match copy_file(src, dst, cancel) {
                            Ok(()) => SyncAction::Copied,
                            Err(e) => SyncAction::Error(format!("{}: {}", src.display(), e)),
                        }
                    } else {
                        SyncAction::Conflict
                    }
                }
                _ => match copy_file(src, dst, cancel) {
                    Ok(()) => SyncAction::Copied,
                    Err(e) => SyncAction::Error(format!("{}: {}", src.display(), e)),
                },
            }
        }
    }
}

fn mtime_diff(a: SystemTime, b: SystemTime) -> std::time::Duration {
    match a.duration_since(b) {
        Ok(d) => d,
        Err(e) => e.duration(),
    }
}

fn copy_file(src: &Path, dst: &Path, cancel: &AtomicBool) -> io::Result<()> {
    let mut infile = fs::File::open(src)?;
    let meta = infile.metadata()?;
    let size = meta.len();
    let part = part_path(dst);
    let mut outfile = fs::File::create(&part)?;
    let result = (|| -> io::Result<()> {
        outfile.set_len(size)?;
        let mut buf = vec![0u8; 64 * 1024];
        let mut written: u64 = 0;
        loop {
            if cancel.load(Ordering::SeqCst) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelado"));
            }
            let n = infile.read(&mut buf)?;
            if n == 0 {
                break;
            }
            outfile.write_all(&buf[..n])?;
            written += n as u64;
        }
        if written != size {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "tamanho do arquivo mudou durante a cópia",
            ));
        }
        outfile.flush()?;
        outfile.set_modified(meta.modified()?)?;
        Ok(())
    })();
    drop(outfile);
    match result {
        Ok(()) => {
            fs::rename(&part, dst)?;
            Ok(())
        }
        Err(e) => {
            let _ = fs::remove_file(&part);
            Err(e)
        }
    }
}

fn part_path(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".cstage.part");
    PathBuf::from(s)
}
/// Encontra pastas de save automáticas dentro da pasta do jogo, até 3 níveis.
pub fn find_auto_save_dirs(game_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect_auto_save_dirs(game_dir, 0, &mut out);
    out
}

fn collect_auto_save_dirs(dir: &Path, level: u32, out: &mut Vec<PathBuf>) {
    if level >= 3 {
        return;
    }
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let ft = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if AUTO_SAVE_DIR_NAMES.contains(&name.as_str()) {
            out.push(entry.path());
        } else {
            collect_auto_save_dirs(&entry.path(), level + 1, out);
        }
    }
}

/// Raiz dos saves do usuário na nuvem.
pub fn cloud_saves_root(library_root: &Path) -> PathBuf {
    library_root.join(CLOUD_SAVES_DIR)
}

/// Rótulo de um caminho de save: `<último nome>-<8 hex>`.
pub fn user_save_label(path: &Path) -> String {
    let last = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "save".to_string());
    let hash = fnv1a64(&path.to_string_lossy().to_lowercase());
    format!("{}-{:08x}", last, hash & 0xffff_ffff)
}

fn fnv1a64(s: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

/// Valida um caminho de save do usuário.
pub fn validate_user_save_path(
    path: &Path,
    library_root: &Path,
    cache_root: &Path,
) -> Result<(), SaveError> {
    if !path.components().any(|c| matches!(c, Component::Normal(_))) {
        return Err(SaveError::Invalid(format!(
            "caminho de save não pode ser raiz de disco: {}",
            path.display()
        )));
    }
    let norm = |p: &Path| -> Vec<String> {
        let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
        abs.components()
            .filter_map(|c| match c {
                Component::CurDir => None,
                Component::RootDir => Some("/".to_string()),
                _ => Some(c.as_os_str().to_string_lossy().to_lowercase()),
            })
            .collect()
    };
    let p_norm = norm(path);
    if p_norm == norm(library_root) {
        return Err(SaveError::Invalid(
            "caminho de save não pode ser o library_root".to_string(),
        ));
    }
    if p_norm == norm(cache_root) {
        return Err(SaveError::Invalid(
            "caminho de save não pode ser o cache_root".to_string(),
        ));
    }
    Ok(())
}

/// Sincroniza os saves automáticos (dentro da pasta do jogo no cache) para a nuvem.
pub fn sync_auto_saves(config: &Config, folder: &str, cancel: &AtomicBool) -> SyncReport {
    let cache_game = Path::new(&config.cache_root).join(folder);
    let lib_game = Path::new(&config.library_root).join(folder);
    let mut report = SyncReport::default();
    for dir in find_auto_save_dirs(&cache_game) {
        let rel = match dir.strip_prefix(&cache_game) {
            Ok(r) => r.to_path_buf(),
            Err(_) => continue,
        };
        report.merge(sync_newer(&dir, &lib_game.join(&rel), cancel));
    }
    report
}

/// Sincroniza os saves do usuário (externos) para a nuvem.
pub fn sync_user_saves(
    config: &Config,
    folder: &str,
    save_paths: &[String],
    cancel: &AtomicBool,
) -> SyncReport {
    let root = cloud_saves_root(Path::new(&config.library_root));
    let mut report = SyncReport::default();
    for sp in save_paths {
        let p = Path::new(sp);
        let cloud = root.join(folder).join(user_save_label(p));
        report.merge(sync_newer(p, &cloud, cancel));
    }
    report
}

/// Restaura os saves do usuário (nuvem -> pasta externa).
pub fn restore_user_saves(
    config: &Config,
    folder: &str,
    save_paths: &[String],
    cancel: &AtomicBool,
) -> SyncReport {
    let root = cloud_saves_root(Path::new(&config.library_root));
    let mut report = SyncReport::default();
    for sp in save_paths {
        let p = Path::new(sp);
        let cloud = root.join(folder).join(user_save_label(p));
        report.merge(sync_newer(&cloud, p, cancel));
    }
    report
}

/// Sincroniza tudo (automáticos + usuário) para a nuvem.
pub fn sync_all_saves(config: &Config, index: &Index, id: &str, cancel: &AtomicBool) -> SyncReport {
    let Some(game) = index.games.iter().find(|g| g.id == id) else {
        return SyncReport {
            errors: vec![format!("jogo '{}' não encontrado no índice", id)],
            ..Default::default()
        };
    };
    let mut report = sync_auto_saves(config, &game.folder, cancel);
    report.merge(sync_user_saves(config, &game.folder, &game.save_paths, cancel));
    report
}

/// Versão HTTP WebDAV de `sync_all_saves`: envia saves automáticos e externos direto pelo
/// cliente WebDAV do TeleDisco sem gravar na unidade T:.
pub fn sync_all_saves_http(
    client: &CloudHttpClient,
    config: &Config,
    index: &Index,
    id: &str,
    cancel: &AtomicBool,
) -> SyncReport {
    let Some(game) = index.games.iter().find(|g| g.id == id) else {
        return SyncReport {
            errors: vec![format!("jogo '{}' não encontrado no índice", id)],
            ..Default::default()
        };
    };

    let cache_game = Path::new(&config.cache_root).join(&game.folder);
    let library_root = Path::new(&config.library_root);
    let retry_delay = std::time::Duration::from_secs(10);
    let mut report = SyncReport::default();

    for dir in find_auto_save_dirs(&cache_game) {
        let rel = match dir.strip_prefix(&cache_game) {
            Ok(r) => r.to_path_buf(),
            Err(_) => continue,
        };
        let remote_base = Path::new(&game.folder).join(&rel);
        let hr = sync_tree_http(client, &dir, library_root, &remote_base, None, retry_delay, cancel);
        report.merge(SyncReport {
            copied: hr.copied,
            bytes: hr.bytes,
            skipped: hr.skipped,
            conflicts: hr.conflicts,
            errors: hr.errors,
        });
    }

    for sp in &game.save_paths {
        let p = Path::new(sp);
        let remote_base = Path::new(CLOUD_SAVES_DIR)
            .join(&game.folder)
            .join(user_save_label(p));
        let hr = sync_tree_http(client, p, library_root, &remote_base, None, retry_delay, cancel);
        report.merge(SyncReport {
            copied: hr.copied,
            bytes: hr.bytes,
            skipped: hr.skipped,
            conflicts: hr.conflicts,
            errors: hr.errors,
        });
    }

    report
}

/// Adiciona um caminho de save externo ao jogo no índice, validando contra raiz/library/cache.
pub fn add_user_save_path(
    index: &mut Index,
    id: &str,
    path: &Path,
    library_root: &Path,
    cache_root: &Path,
) -> Result<String, SaveError> {
    validate_user_save_path(path, library_root, cache_root)?;
    let normalized = path.to_string_lossy().trim().to_string();
    if normalized.is_empty() {
        return Err(SaveError::Invalid("caminho de save vazio".to_string()));
    }
    let game = index
        .games
        .iter_mut()
        .find(|g| g.id == id)
        .ok_or_else(|| SaveError::Invalid(format!("jogo '{}' não encontrado no índice", id)))?;
    if !game
        .save_paths
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(&normalized))
    {
        game.save_paths.push(normalized.clone());
    }
    Ok(normalized)
}

/// Remove um caminho de save externo do jogo no índice.
pub fn remove_user_save_path(index: &mut Index, id: &str, path: &str) -> Result<bool, SaveError> {
    let game = index
        .games
        .iter_mut()
        .find(|g| g.id == id)
        .ok_or_else(|| SaveError::Invalid(format!("jogo '{}' não encontrado no índice", id)))?;
    let before = game.save_paths.len();
    game.save_paths
        .retain(|existing| !existing.eq_ignore_ascii_case(path.trim()));
    Ok(game.save_paths.len() < before)
}

/// Limite máximo de pastas candidatas retornadas na descoberta de saves.
pub const SAVE_DISCOVERY_MAX_GROUPS: usize = 200;
/// Tempo máximo de varredura na descoberta de saves.
pub const SAVE_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(60);

/// Pastas de ruído ignoradas na descoberta de saves (minúsculas).
pub const SAVE_DISCOVERY_NOISE_DIRS: [&str; 11] = [
    "temp",
    "cache",
    "gpucache",
    "code cache",
    "crashpad",
    "logs",
    "d3dscache",
    "nvidia",
    "microsoft",
    "packages",
    "programs",
];

/// Retorna `true` se o nome da pasta for considerado ruído na descoberta de saves.
pub fn is_noise_dir_name(name: &str) -> bool {
    let lower = name.trim().to_lowercase();
    SAVE_DISCOVERY_NOISE_DIRS.iter().any(|n| *n == lower)
}

/// Pasta candidata descoberta após fechar um jogo sem saves configurados.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveCandidate {
    pub path: String,
    pub size_bytes: u64,
    pub file_count: u64,
}

/// Resultado da descoberta de saves.
#[derive(Debug, Default, Clone)]
pub struct DiscoveryResult {
    pub candidates: Vec<SaveCandidate>,
    pub timed_out: bool,
    pub truncated: bool,
}

/// Raízes padrão no Windows para descoberta de saves:
/// `%APPDATA%`, `%LOCALAPPDATA%` (incluindo `LocalLow`), `Documents`/`Documentos` e `Saved Games`.
pub fn default_save_discovery_roots() -> Vec<PathBuf> {
    let mut raw = Vec::new();
    if let Ok(p) = std::env::var("APPDATA") {
        if !p.trim().is_empty() {
            raw.push(PathBuf::from(p));
        }
    }
    if let Ok(p) = std::env::var("LOCALAPPDATA") {
        if !p.trim().is_empty() {
            let local = PathBuf::from(p);
            if let Some(parent) = local.parent() {
                raw.push(parent.join("LocalLow"));
            }
            raw.push(local);
        }
    }
    if let Ok(p) = std::env::var("USERPROFILE") {
        if !p.trim().is_empty() {
            let home = PathBuf::from(p);
            raw.push(home.join("AppData").join("LocalLow"));
            raw.push(home.join("Documents"));
            raw.push(home.join("Documentos"));
            raw.push(home.join("Saved Games"));
        }
    }

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for p in raw {
        if !p.is_dir() {
            continue;
        }
        let key = p.to_string_lossy().to_lowercase();
        if seen.insert(key) {
            out.push(p);
        }
    }
    out
}

/// Agrupa o caminho relativo do arquivo modificado pela pasta de nível 2 ou 3 (ou nível 1 se não houver subpasta).
fn group_dir_for_file(root: &Path, file_path: &Path) -> Option<PathBuf> {
    let rel = file_path.strip_prefix(root).ok()?;
    let comps: Vec<_> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect();
    // Precisa ter pelo menos 1 pasta + arquivo (len >= 2). Arquivo direto na raiz é ignorado.
    if comps.len() < 2 {
        return None;
    }
    let dir_depth = comps.len() - 1;
    let take_levels = dir_depth.min(3);
    let mut out = root.to_path_buf();
    for comp in comps.into_iter().take(take_levels) {
        out.push(comp);
    }
    Some(out)
}

/// Percorre as raízes informadas (só metadados) procurando arquivos com `mtime >= session_start`,
/// ignorando pastas de ruído, agrupando por pasta de nível 2 ou 3, com limite de resultados e tempo.
pub fn discover_save_candidates_in_roots(
    roots: &[PathBuf],
    session_start: SystemTime,
    max_groups: usize,
    timeout: Duration,
) -> DiscoveryResult {
    discover_save_candidates_with_hook(roots, session_start, max_groups, timeout, &mut || {})
}

fn discover_save_candidates_with_hook<F>(
    roots: &[PathBuf],
    session_start: SystemTime,
    max_groups: usize,
    timeout: Duration,
    on_step: &mut F,
) -> DiscoveryResult
where
    F: FnMut(),
{
    let started = Instant::now();
    let mut groups: HashMap<PathBuf, (u64, u64)> = HashMap::new();
    let mut timed_out = false;
    let mut truncated = false;

    'outer: for root in roots {
        if !root.is_dir() {
            continue;
        }
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            on_step();
            if started.elapsed() >= timeout {
                timed_out = true;
                break 'outer;
            }
            let entries = match fs::read_dir(&dir) {
                Ok(e) => e,
                Err(_) => continue,
            };
            for entry in entries.flatten() {
                if started.elapsed() >= timeout {
                    timed_out = true;
                    break 'outer;
                }
                let path = entry.path();
                let meta = match fs::symlink_metadata(&path) {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                if meta.file_type().is_symlink() {
                    continue;
                }
                if meta.is_dir() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if is_noise_dir_name(&name) {
                        continue;
                    }
                    stack.push(path);
                } else if meta.is_file() {
                    let Ok(mtime) = meta.modified() else {
                        continue;
                    };
                    if mtime < session_start {
                        continue;
                    }
                    let Some(group_dir) = group_dir_for_file(root, &path) else {
                        continue;
                    };
                    if !groups.contains_key(&group_dir) && groups.len() >= max_groups {
                        truncated = true;
                        break 'outer;
                    }
                    let entry = groups.entry(group_dir).or_insert((0, 0));
                    entry.0 = entry.0.saturating_add(meta.len());
                    entry.1 += 1;
                }
            }
        }
    }

    let mut candidates: Vec<SaveCandidate> = groups
        .into_iter()
        .map(|(p, (size_bytes, file_count))| SaveCandidate {
            path: p.to_string_lossy().into_owned(),
            size_bytes,
            file_count,
        })
        .collect();
    candidates.sort_by(|a, b| b.size_bytes.cmp(&a.size_bytes).then_with(|| a.path.cmp(&b.path)));

    DiscoveryResult {
        candidates,
        timed_out,
        truncated,
    }
}

/// Executa a descoberta de saves nas pastas padrão do usuário (máx. 200 grupos, máx. 60 s).
pub fn discover_save_candidates(session_start: SystemTime) -> DiscoveryResult {
    discover_save_candidates_in_roots(
        &default_save_discovery_roots(),
        session_start,
        SAVE_DISCOVERY_MAX_GROUPS,
        SAVE_DISCOVERY_TIMEOUT,
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "cloudstage_saves_test_{}_{}_{}",
            tag,
            std::process::id(),
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn write(root: &Path, rel: &str, bytes: &[u8]) {
        let p = root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, bytes).unwrap();
    }

    #[test]
    fn sync_copies_skips_and_never_deletes() {
        let base = temp_dir("sync_basic");
        let src = base.join("src");
        let dst = base.join("dst");
        write(&src, "a.txt", b"a");
        let cancel = AtomicBool::new(false);
        let r = sync_newer(&src, &dst, &cancel);
        assert_eq!(r.copied, 1);
        let r2 = sync_newer(&src, &dst, &cancel);
        assert_eq!(r2.copied, 0);
        assert_eq!(r2.skipped, 1);
        write(&dst, "keep.txt", b"k");
        let _ = sync_newer(&src, &dst, &cancel);
        assert!(dst.join("keep.txt").exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn sync_conflict_when_dst_newer() {
        let base = temp_dir("sync_conflict");
        let src = base.join("src");
        let dst = base.join("dst");
        write(&src, "c.txt", b"old");
        write(&dst, "c.txt", b"new");
        let f = fs::OpenOptions::new().write(true).open(dst.join("c.txt")).unwrap();
        f.set_modified(SystemTime::now() + std::time::Duration::from_secs(10))
            .unwrap();
        drop(f);
        let cancel = AtomicBool::new(false);
        let r = sync_newer(&src, &dst, &cancel);
        assert_eq!(r.conflicts.len(), 1);
        assert_eq!(r.copied, 0);
        assert_eq!(fs::read(dst.join("c.txt")).unwrap(), b"new");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn finds_auto_save_dirs_up_to_3_levels() {
        let base = temp_dir("auto_dirs");
        let game = base.join("game");
        write(&game, "SaveGame/slot.sav", b"x");
        write(&game, "sub/Saves/slot.sav", b"x");
        write(&game, "a/b/Profile/x", b"x");
        write(&game, "a/b/c/Saved/x", b"x"); // nível 4: não deve ser achado
        write(&game, "Data/other.txt", b"x");
        let dirs = find_auto_save_dirs(&game);
        assert_eq!(dirs.len(), 3, "achou {:?}", dirs);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn user_save_label_and_validation() {
        let label = user_save_label(Path::new("C:\\Users\\X\\AppData\\Local\\Game\\Saves"));
        assert!(label.contains("Saves-"), "{}", label);
        let lib = Path::new("C:\\lib");
        let cache = Path::new("C:\\cache");
        assert!(validate_user_save_path(Path::new("C:\\"), lib, cache).is_err());
        assert!(validate_user_save_path(Path::new("C:\\lib"), lib, cache).is_err());
        assert!(validate_user_save_path(Path::new("C:\\cache"), lib, cache).is_err());
        assert!(validate_user_save_path(Path::new("C:\\Users\\X\\Saves"), lib, cache).is_ok());
    }

    #[test]
    fn add_and_remove_user_save_path_validates_and_updates() {
        use crate::index::{Game, INDEX_VERSION};
        let mut idx = Index {
            version: INDEX_VERSION,
            library_root: "C:\\lib".to_string(),
            scanned_at: 0,
            games: vec![Game {
                id: "jogo".to_string(),
                folder: "Jogo".to_string(),
                title: "Jogo".to_string(),
                size_bytes: 10,
                file_count: 1,
                exe_candidates: Vec::new(),
                exe_auto: None,
                exe_override: None,
                save_paths: Vec::new(),
                cover: None,
                playtime_secs: 0,
                max_mtime: None,
            }],
        };
        assert!(add_user_save_path(
            &mut idx,
            "jogo",
            Path::new("C:\\"),
            Path::new("C:\\lib"),
            Path::new("C:\\cache")
        )
        .is_err());

        let added = add_user_save_path(
            &mut idx,
            "jogo",
            Path::new("C:\\Users\\X\\Saves"),
            Path::new("C:\\lib"),
            Path::new("C:\\cache"),
        )
        .unwrap();
        assert_eq!(added, "C:\\Users\\X\\Saves");
        assert_eq!(idx.games[0].save_paths.len(), 1);
        assert!(remove_user_save_path(&mut idx, "jogo", &added).unwrap());
        assert!(idx.games[0].save_paths.is_empty());
    }

    #[test]
    fn discovery_ignores_noise_dirs() {
        let base = temp_dir("disc_noise");
        let appdata = base.join("AppData").join("Roaming");
        let start = SystemTime::now() - Duration::from_secs(5);

        write(&appdata, "Temp/a/b.tmp", b"noise");
        write(&appdata, "Cache/x/y.bin", b"noise");
        write(&appdata, "GPUCache/a/b.bin", b"noise");
        write(&appdata, "Code Cache/a/b.bin", b"noise");
        write(&appdata, "Crashpad/a/b.dmp", b"noise");
        write(&appdata, "Logs/a/b.log", b"noise");
        write(&appdata, "D3DSCache/a/b.bin", b"noise");
        write(&appdata, "NVIDIA/a/b.bin", b"noise");
        write(&appdata, "Microsoft/a/b.bin", b"noise");
        write(&appdata, "Packages/a/b.bin", b"noise");
        write(&appdata, "Programs/a/b.bin", b"noise");
        write(&appdata, "Studio/RealGame/save.dat", b"12345");

        let res = discover_save_candidates_in_roots(
            &[appdata.clone()],
            start,
            SAVE_DISCOVERY_MAX_GROUPS,
            SAVE_DISCOVERY_TIMEOUT,
        );
        assert_eq!(res.candidates.len(), 1);
        assert_eq!(
            res.candidates[0].path,
            appdata.join("Studio").join("RealGame").to_string_lossy()
        );
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn discovery_groups_by_level_2_or_3() {
        let base = temp_dir("disc_group");
        let appdata = base.join("AppData").join("Local");
        let start = SystemTime::now() - Duration::from_secs(5);

        // Nível 2: Studio/GameA
        write(&appdata, "Studio/GameA/slot1.sav", b"1234");
        write(&appdata, "Studio/GameA/slot2.sav", b"5678");
        // Nível 3 (com subpasta de nível 4 agrupada no nível 3): Pub/GameB/Saves/Profile1/data.bin
        write(&appdata, "Pub/GameB/Saves/Profile1/data.bin", b"abcdef");

        let res = discover_save_candidates_in_roots(
            &[appdata.clone()],
            start,
            SAVE_DISCOVERY_MAX_GROUPS,
            SAVE_DISCOVERY_TIMEOUT,
        );
        assert_eq!(res.candidates.len(), 2);
        let paths: Vec<&str> = res.candidates.iter().map(|c| c.path.as_str()).collect();
        let g2 = appdata.join("Studio").join("GameA").to_string_lossy().into_owned();
        let g3 = appdata
            .join("Pub")
            .join("GameB")
            .join("Saves")
            .to_string_lossy()
            .into_owned();
        assert!(paths.contains(&g2.as_str()));
        assert!(paths.contains(&g3.as_str()));

        let c2 = res.candidates.iter().find(|c| c.path == g2).unwrap();
        assert_eq!(c2.size_bytes, 8);
        assert_eq!(c2.file_count, 2);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn discovery_respects_timeout() {
        let base = temp_dir("disc_timeout");
        let appdata = base.join("AppData").join("Roaming");
        let start = SystemTime::now() - Duration::from_secs(5);
        write(&appdata, "Studio/GameA/slot1.sav", b"1234");

        let res = discover_save_candidates_with_hook(
            &[appdata],
            start,
            SAVE_DISCOVERY_MAX_GROUPS,
            Duration::from_millis(10),
            &mut || {
                std::thread::sleep(Duration::from_millis(25));
            },
        );
        assert!(res.timed_out);
        fs::remove_dir_all(&base).unwrap();
    }
}



