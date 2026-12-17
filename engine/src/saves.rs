//! Saves: sincronização nuvem <-> cache e caminhos externos do usuário.

use crate::config::Config;
use crate::index::Index;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

/// Tolerância de mtime na comparação (2 s).
const MTIME_TOLERANCE_SECS: u64 = 2;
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
                SyncAction::Copied => report.copied += 1,
                SyncAction::Skipped => report.skipped += 1,
                SyncAction::Conflict => report.conflicts.push(rel.to_string_lossy().into_owned()),
                SyncAction::Error(e) => report.errors.push(e),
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
    library_root.join("_CloudStageSaves")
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
}



