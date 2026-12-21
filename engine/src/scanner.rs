//! Scanner da biblioteca: descobre jogos, tamanhos e o executável principal.

use crate::index::{Game, Index, INDEX_VERSION};
use std::collections::HashMap;
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// Número padrão de threads do scanner.
pub const DEFAULT_SCAN_THREADS: usize = 8;
/// Limite mínimo de threads do scanner.
pub const MIN_SCAN_THREADS: usize = 1;
/// Limite máximo de threads do scanner.
pub const MAX_SCAN_THREADS: usize = 16;

const MAX_EXE_DEPTH: u32 = 4;
const MAX_CANDIDATES: usize = 5;

/// Instantâneo de tamanho total e contagem de arquivos de uma pasta de jogo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FolderSnapshot {
    pub size_bytes: u64,
    pub file_count: u64,
}

/// Mede apenas tamanho total e número de arquivos de uma pasta de jogo.
pub fn measure_game_folder(game_dir: &Path) -> io::Result<FolderSnapshot> {
    if !fs::metadata(game_dir).map(|m| m.is_dir()).unwrap_or(false) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("pasta do jogo não encontrada: {}", game_dir.display()),
        ));
    }
    let mut size_bytes = 0u64;
    let mut file_count = 0u64;
    let mut stack = vec![game_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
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
                stack.push(path);
            } else if meta.is_file() {
                size_bytes = size_bytes.saturating_add(meta.len());
                file_count += 1;
            }
        }
    }
    Ok(FolderSnapshot {
        size_bytes,
        file_count,
    })
}

/// Compara duas leituras consecutivas (via função injetável) para verificar estabilidade.
pub fn check_stability_with<F>(mut read_snapshot: F) -> io::Result<(FolderSnapshot, bool)>
where
    F: FnMut() -> io::Result<FolderSnapshot>,
{
    let first = read_snapshot()?;
    let second = read_snapshot()?;
    Ok((second, first == second))
}

/// Um erro de varredura associado a um jogo.
#[derive(Debug, Clone)]
pub struct ScanError {
    pub game: String,
    pub message: String,
}

/// Relatório da varredura: erros por jogo e avisos.
#[derive(Debug, Default, Clone)]
pub struct ScanReport {
    pub errors: Vec<ScanError>,
    pub warnings: Vec<String>,
}

/// Limpa o nome de uma pasta para virar título legível.
pub fn clean_title(name: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    for c in name.chars() {
        match c {
            '[' | '(' => depth += 1,
            ']' | ')' => {
                if depth > 0 {
                    depth -= 1;
                }
            }
            _ if depth == 0 => {
                if c == '_' || c == '.' {
                    out.push(' ');
                } else {
                    out.push(c);
                }
            }
            _ => {}
        }
    }
    let collapsed = collapse_spaces(&out);
    let trimmed = collapsed.trim().to_string();
    if trimmed.is_empty() {
        name.to_string()
    } else {
        trimmed
    }
}

fn collapse_spaces(s: &str) -> String {
    let mut out = String::new();
    let mut last_space = false;
    for c in s.chars() {
        if c == ' ' {
            if !last_space {
                out.push(' ');
            }
            last_space = true;
        } else {
            out.push(c);
            last_space = false;
        }
    }
    out
}
/// Resultado interno da varredura de um único jogo.
struct ScannedGame {
    folder: String,
    size_bytes: u64,
    file_count: u64,
    max_mtime: Option<u64>,
    exe_candidates: Vec<String>,
    exe_auto: Option<String>,
    override_found: bool,
    errors: Vec<String>,
}

struct ExeCandidate {
    rel: String,
    depth: u32,
    stem: String,
    size: u64,
    score: i32,
}

enum GameDirResult {
    Scanned(ScannedGame),
    Failed { folder: String, message: String },
}

/// Varre a biblioteca em `root` e devolve o índice + o relatório.
///
/// `threads` é limitado entre 1 e 16. `previous` (quando existir) é usado para
/// preservar os campos do usuário (`exe_override`, `save_paths`, `cover`,
/// `playtime_secs`) dos jogos já conhecidos.
pub fn scan_library(
    root: &Path,
    threads: usize,
    previous: Option<&Index>,
) -> io::Result<(Index, ScanReport)> {
    scan_library_with_progress(root, threads, previous, &mut |_, _| {})
}

/// Igual a `scan_library`, mas chama `on_progress(feitos, total)` a cada jogo varrido
/// (inclusive `on_progress(0, total)` antes de começar).
pub fn scan_library_with_progress(
    root: &Path,
    threads: usize,
    previous: Option<&Index>,
    on_progress: &mut dyn FnMut(usize, usize),
) -> io::Result<(Index, ScanReport)> {
    let threads = threads.clamp(MIN_SCAN_THREADS, MAX_SCAN_THREADS);

    if !root.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "biblioteca não encontrada: {} (a unidade T: está montada?)",
                root.display()
            ),
        ));
    }

    let entries = fs::read_dir(root).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "não consegui abrir a biblioteca {}: {} (a unidade T: está montada?)",
                root.display(),
                e
            ),
        )
    })?;

    let mut folders: Vec<String> = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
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
            if !is_ignored_root_dir(&name) {
                folders.push(name);
            }
        }
    }

    // Mapa do índice anterior por `folder`, para preservar campos do usuário.
    let prev_map: HashMap<String, &Game> = previous
        .map(|p| p.games.iter().map(|g| (g.folder.clone(), g)).collect())
        .unwrap_or_default();

    // Caminhos de override (normalizados) para validar dentro das threads.
    let overrides: HashMap<String, String> = prev_map
        .iter()
        .filter_map(|(folder, g)| {
            g.exe_override
                .as_ref()
                .map(|o| (folder.clone(), o.replace('\\', "/").to_lowercase()))
        })
        .collect();

    on_progress(0, folders.len());
    let results = scan_games_parallel(root, &folders, threads, &overrides, on_progress);

    let mut report = ScanReport::default();
    let mut games: Vec<Game> = Vec::new();

    for res in results {
        match res {
            GameDirResult::Scanned(scanned) => {
                let mut game = Game {
                    id: String::new(),
                    folder: scanned.folder.clone(),
                    title: clean_title(&scanned.folder),
                    size_bytes: scanned.size_bytes,
                    file_count: scanned.file_count,
                    exe_candidates: scanned.exe_candidates,
                    exe_auto: scanned.exe_auto,
                    exe_override: None,
                    save_paths: Vec::new(),
                    cover: None,
                    playtime_secs: 0,
                    max_mtime: scanned.max_mtime,
                };
                if let Some(prev) = prev_map.get(&scanned.folder) {
                    game.exe_override = prev.exe_override.clone();
                    game.save_paths = prev.save_paths.clone();
                    game.cover = prev.cover.clone();
                    game.playtime_secs = prev.playtime_secs;
                    if game.exe_override.is_some() && !scanned.override_found {
                        let old = game.exe_override.take().unwrap_or_default();
                        report.warnings.push(format!(
                            "jogo '{}': exe_override '{}' não existe mais; override limpo",
                            scanned.folder, old
                        ));
                    }
                }
                for err in &scanned.errors {
                    report.errors.push(ScanError {
                        game: scanned.folder.clone(),
                        message: err.clone(),
                    });
                }
                games.push(game);
            }
            GameDirResult::Failed { folder, message } => {
                report.errors.push(ScanError { game: folder, message });
            }
        }
    }

    // Ordem determinística (título, depois pasta).
    games.sort_by(|a, b| {
        a.title
            .to_lowercase()
            .cmp(&b.title.to_lowercase())
            .then_with(|| a.folder.cmp(&b.folder))
    });

    // ids únicos, com sufixo -2, -3 em caso de colisão; id vazio vira "jogo-N".
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut fallback = 0usize;
    for g in games.iter_mut() {
        let mut base = slugify(&g.title);
        if base.is_empty() {
            fallback += 1;
            base = format!("jogo-{}", fallback);
        }
        let n = seen.entry(base.clone()).or_insert(0);
        *n += 1;
        g.id = if *n == 1 { base } else { format!("{}-{}", base, *n) };
    }

    let index = Index {
        version: INDEX_VERSION,
        library_root: root.display().to_string(),
        scanned_at: unix_now(),
        games,
    };

    Ok((index, report))
}
fn scan_games_parallel(
    root: &Path,
    folders: &[String],
    threads: usize,
    overrides: &HashMap<String, String>,
    on_progress: &mut dyn FnMut(usize, usize),
) -> Vec<GameDirResult> {
    let n = threads.min(folders.len());
    if n == 0 {
        return Vec::new();
    }
    let total = folders.len();
    let queue = Arc::new(Mutex::new(folders.iter().cloned().collect::<VecDeque<_>>()));
    let overrides = Arc::new(overrides.clone());
    let root = Arc::new(root.to_path_buf());
    let (tx, rx) = std::sync::mpsc::channel::<GameDirResult>();

    let mut handles = Vec::with_capacity(n);
    for _ in 0..n {
        let queue = Arc::clone(&queue);
        let overrides = Arc::clone(&overrides);
        let root = Arc::clone(&root);
        let tx = tx.clone();
        handles.push(std::thread::spawn(move || loop {
            let folder = {
                let mut q = queue.lock().unwrap();
                q.pop_front()
            };
            let folder = match folder {
                Some(f) => f,
                None => break,
            };
            let ov = overrides.get(&folder).map(|s| s.as_str());
            let res = match scan_game(&root, &folder, ov) {
                Ok(scanned) => GameDirResult::Scanned(scanned),
                Err(message) => GameDirResult::Failed { folder, message },
            };
            if tx.send(res).is_err() {
                break;
            }
        }));
    }
    drop(tx);

    let mut out = Vec::with_capacity(total);
    let mut done = 0usize;
    for res in rx {
        out.push(res);
        done += 1;
        on_progress(done, total);
    }
    for h in handles {
        let _ = h.join();
    }
    out
}

fn scan_game(root: &Path, folder: &str, override_lower: Option<&str>) -> Result<ScannedGame, String> {
    let game_dir = root.join(folder);
    let mut st = ScannedGame {
        folder: folder.to_string(),
        size_bytes: 0,
        file_count: 0,
        max_mtime: None,
        exe_candidates: Vec::new(),
        exe_auto: None,
        override_found: false,
        errors: Vec::new(),
    };
    let folder_alnum = alnum_lower(folder);
    match fs::read_dir(&game_dir) {
        Ok(_) => {
            let mut candidates: Vec<ExeCandidate> = Vec::new();
            walk_game_dir(
                &game_dir,
                &game_dir,
                0,
                false,
                override_lower,
                &folder_alnum,
                &mut st,
                &mut candidates,
            );
            let (cand_paths, auto) = select_exe(&mut candidates, &folder_alnum);
            st.exe_candidates = cand_paths;
            st.exe_auto = auto;
            Ok(st)
        }
        Err(e) => Err(format!(
            "não consegui abrir a pasta do jogo '{}' ({}): {}",
            folder,
            game_dir.display(),
            e
        )),
    }
}

fn walk_game_dir(
    dir: &Path,
    game_root: &Path,
    depth: u32,
    in_excluded: bool,
    override_lower: Option<&str>,
    folder_alnum: &str,
    st: &mut ScannedGame,
    candidates: &mut Vec<ExeCandidate>,
) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            st.errors
                .push(format!("não consegui ler {}: {}", dir.display(), e));
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                st.errors
                    .push(format!("entrada inválida em {}: {}", dir.display(), e));
                continue;
            }
        };
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                st.errors
                    .push(format!("não consegui metadados de {}: {}", path.display(), e));
                continue;
            }
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            let name_lower = entry.file_name().to_string_lossy().to_lowercase();
            let excluded = in_excluded || is_excluded_dir_name(&name_lower);
            walk_game_dir(&path, game_root, depth + 1, excluded, override_lower, folder_alnum, st, candidates);
        } else if meta.is_file() {
            st.size_bytes = st.size_bytes.saturating_add(meta.len());
            st.file_count += 1;
            if let Ok(mod_time) = meta.modified() {
                if let Ok(secs) = mod_time.duration_since(UNIX_EPOCH) {
                    let s = secs.as_secs();
                    st.max_mtime = Some(st.max_mtime.map_or(s, |cur| cur.max(s)));
                }
            }

            let need_candidate_check = !in_excluded && depth <= MAX_EXE_DEPTH;
            if !need_candidate_check && override_lower.is_none() {
                continue;
            }

            let name_lower = entry.file_name().to_string_lossy().to_lowercase();
            let rel = match path.strip_prefix(game_root) {
                Ok(r) => r.to_string_lossy().replace('\\', "/"),
                Err(_) => continue,
            };

            if let Some(ov) = override_lower {
                if rel.to_lowercase() == ov {
                    st.override_found = true;
                }
            }

            if need_candidate_check && is_exe_name(&name_lower) {
                let stem = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let stem_alnum = alnum_lower(&stem);
                if !is_discarded_exe_name(&name_lower, &stem_alnum, folder_alnum) {
                    candidates.push(ExeCandidate {
                        rel,
                        depth,
                        stem,
                        size: meta.len(),
                        score: 0,
                    });
                }
            }
        }
    }
}
fn select_exe(candidates: &mut Vec<ExeCandidate>, folder_alnum: &str) -> (Vec<String>, Option<String>) {
    if candidates.is_empty() {
        return (Vec::new(), None);
    }
    let max_size = candidates.iter().map(|c| c.size).max().unwrap_or(0);
    for c in candidates.iter_mut() {
        c.score = score_candidate(c, folder_alnum, max_size);
    }
    candidates.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.rel.len().cmp(&b.rel.len()))
            .then_with(|| a.rel.cmp(&b.rel))
    });
    let auto = candidates[0].rel.clone();
    let paths = candidates
        .iter()
        .take(MAX_CANDIDATES)
        .map(|c| c.rel.clone())
        .collect();
    (paths, Some(auto))
}

fn score_candidate(c: &ExeCandidate, folder_alnum: &str, max_size: u64) -> i32 {
    let mut score = 0;
    match c.depth {
        0 => score += 50,
        1 => score += 25,
        2 => score += 10,
        _ => {}
    }
    let stem_alnum = alnum_lower(&c.stem);
    if !stem_alnum.is_empty() && !folder_alnum.is_empty() {
        if stem_alnum == folder_alnum {
            score += 40;
        } else if stem_alnum.contains(folder_alnum)
            || folder_alnum.contains(stem_alnum.as_str())
        {
            score += 20;
        }
    }
    if c.size == max_size {
        score += 10;
    }
    let stem_lower = c.stem.to_lowercase();
    for bad in ["server", "editor", "benchmark", "config", "settings"] {
        if stem_lower.contains(bad) {
            score -= 15;
            break;
        }
    }
    score
}

fn alnum_lower(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn slugify(s: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for c in s.chars() {
        let mapped = transliterate(c);
        let lower = mapped.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Troca acentos comuns (português/latim) por letras sem acento.
fn transliterate(c: char) -> char {
    match c {
        'á' | 'à' | 'â' | 'ã' | 'ä' | 'Á' | 'À' | 'Â' | 'Ã' | 'Ä' => 'a',
        'é' | 'è' | 'ê' | 'ë' | 'É' | 'È' | 'Ê' | 'Ë' => 'e',
        'í' | 'ì' | 'î' | 'ï' | 'Í' | 'Ì' | 'Î' | 'Ï' => 'i',
        'ó' | 'ò' | 'ô' | 'õ' | 'ö' | 'Ó' | 'Ò' | 'Ô' | 'Õ' | 'Ö' => 'o',
        'ú' | 'ù' | 'û' | 'ü' | 'Ú' | 'Ù' | 'Û' | 'Ü' => 'u',
        'ç' | 'Ç' => 'c',
        'ñ' | 'Ñ' => 'n',
        _ => c,
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn is_ignored_root_dir(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.starts_with('.')
        || lower.starts_with('$')
        || lower == "system volume information"
        || lower == "$recycle.bin"
        || lower == "_cloudstagesaves"
}

fn is_excluded_dir_name(name_lower: &str) -> bool {
    const DIRS: [&str; 7] = [
        "_commonredist",
        "redist",
        "redistributables",
        "directx",
        "dotnet",
        "vcredist",
        "__installer",
    ];
    DIRS.iter().any(|d| *d == name_lower)
}

fn is_exe_name(name_lower: &str) -> bool {
    name_lower.ends_with(".exe")
}

fn is_discarded_exe_name(name_lower: &str, stem_alnum: &str, folder_alnum: &str) -> bool {
    // Nunca descarta um exe cujo nome (sem extensão) é igual ao da pasta do jogo.
    if !stem_alnum.is_empty() && stem_alnum == folder_alnum {
        return false;
    }
    const PREFIXES: [&str; 14] = [
        "unins",
        "crashhandler",
        "crashreport",
        "crashreporter",
        "crashpad",
        "crashsender",
        "dxsetup",
        "dxwebsetup",
        "vcredist",
        "vc_redist",
        "ue4prereq",
        "unitycrashhandler",
        "oalinst",
        "dotnet",
    ];
    PREFIXES.iter().any(|p| name_lower.starts_with(p))
}
/// Resultado da varredura de uma única pasta de jogo.
#[derive(Debug, Clone)]
pub struct SingleGameScan {
    pub folder: String,
    pub title: String,
    pub size_bytes: u64,
    pub file_count: u64,
    pub max_mtime: Option<u64>,
    pub exe_candidates: Vec<String>,
    pub exe_auto: Option<String>,
    pub errors: Vec<String>,
}

/// Retorna `true` para pastas que devem ser ignoradas na raiz (começando com `.` ou `$`, etc.).
pub fn is_ignored_folder_name(name: &str) -> bool {
    is_ignored_root_dir(name)
}

/// Varre uma única pasta de jogo dentro de `root`, reaproveitando a detecção de exe do scanner.
pub fn scan_single_game(root: &Path, folder: &str) -> Result<SingleGameScan, String> {
    let scanned = scan_game(root, folder, None)?;
    Ok(SingleGameScan {
        title: clean_title(&scanned.folder),
        folder: scanned.folder,
        size_bytes: scanned.size_bytes,
        file_count: scanned.file_count,
        max_mtime: scanned.max_mtime,
        exe_candidates: scanned.exe_candidates,
        exe_auto: scanned.exe_auto,
        errors: scanned.errors,
    })
}

/// Gera um id único baseado em `title` sem colidir com `existing_ids`.
pub fn make_unique_id(title: &str, existing_ids: &std::collections::HashSet<String>) -> String {
    let mut base = slugify(title);
    if base.is_empty() {
        base = "jogo".to_string();
    }
    if !existing_ids.contains(&base) {
        return base;
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{}-{}", base, n);
        if !existing_ids.contains(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

/// Varre apenas `root/<folder>` e insere ou atualiza a entrada correspondente em `index`.
pub fn upsert_scanned_game(
    index: &mut Index,
    root: &Path,
    folder: &str,
    preferred_id: Option<&str>,
) -> Result<Game, String> {
    let scanned = scan_single_game(root, folder)?;
    if let Some(existing) = index.games.iter_mut().find(|g| g.folder == folder) {
        existing.title = scanned.title;
        existing.size_bytes = scanned.size_bytes;
        existing.file_count = scanned.file_count;
        existing.exe_candidates = scanned.exe_candidates;
        existing.exe_auto = scanned.exe_auto;
        existing.max_mtime = scanned.max_mtime;
        return Ok(existing.clone());
    }

    let existing_ids: std::collections::HashSet<String> =
        index.games.iter().map(|g| g.id.clone()).collect();
    let id = match preferred_id {
        Some(pid) if !pid.trim().is_empty() && !existing_ids.contains(pid) => pid.to_string(),
        _ => make_unique_id(&scanned.title, &existing_ids),
    };

    let game = Game {
        id,
        folder: scanned.folder,
        title: scanned.title,
        size_bytes: scanned.size_bytes,
        file_count: scanned.file_count,
        exe_candidates: scanned.exe_candidates,
        exe_auto: scanned.exe_auto,
        exe_override: None,
        save_paths: Vec::new(),
        cover: None,
        playtime_secs: 0,
        max_mtime: scanned.max_mtime,
    };
    index.games.push(game.clone());
    index.games.sort_by(|a, b| {
        a.title
            .to_lowercase()
            .cmp(&b.title.to_lowercase())
            .then_with(|| a.folder.cmp(&b.folder))
    });
    Ok(game)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::set_exe_override;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn temp_dir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "cloudstage_scan_test_{}_{}_{}",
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

    fn write_file(root: &Path, rel: &str, bytes: &[u8]) {
        let p = root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, bytes).unwrap();
    }

    #[test]
    fn clean_title_examples() {
        assert_eq!(clean_title("Hollow_Knight.v1.5 [Repack]"), "Hollow Knight v1 5");
        assert_eq!(clean_title("Game (USA)"), "Game");
        assert_eq!(clean_title("A.B.C"), "A B C");
        assert_eq!(clean_title("Only_Brackets_[x]"), "Only Brackets");
        assert_eq!(clean_title("[empty]"), "[empty]");
        assert_eq!(clean_title("  leading.trailing  "), "leading trailing");
    }

    #[test]
    fn picks_main_exe_over_uninstaller() {
        let base = temp_dir("exe_main");
        let lib = base.join("lib");
        write_file(&lib, "Game/game.exe", b"MZgame");
        write_file(&lib, "Game/unins000.exe", b"MZ");
        write_file(&lib, "Game/data.txt", b"x");
        let (index, report) = scan_library(&lib, 4, None).unwrap();
        assert!(report.errors.is_empty());
        assert_eq!(index.games.len(), 1);
        let g = &index.games[0];
        assert_eq!(g.folder, "Game");
        assert_eq!(g.exe_auto.as_deref(), Some("game.exe"));
        assert!(g.exe_candidates.iter().any(|c| c == "game.exe"));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn picks_root_exe_over_shipping() {
        let base = temp_dir("exe_unreal");
        let lib = base.join("lib");
        write_file(&lib, "MyGame/MyGame.exe", b"small");
        write_file(&lib, "MyGame/Binaries/Win64/MyGame-Win64-Shipping.exe", b"muito maior que o exe da raiz");
        let (index, _) = scan_library(&lib, 4, None).unwrap();
        assert_eq!(index.games[0].exe_auto.as_deref(), Some("MyGame.exe"));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn ignores_exe_inside_redist() {
        let base = temp_dir("exe_redist");
        let lib = base.join("lib");
        write_file(&lib, "RedistGame/_CommonRedist/vcredist_x64.exe", b"MZ");
        write_file(&lib, "RedistGame/data.txt", b"x");
        let (index, _) = scan_library(&lib, 4, None).unwrap();
        let g = &index.games[0];
        assert!(g.exe_auto.is_none());
        assert!(g.exe_candidates.is_empty());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn game_without_exe_has_null() {
        let base = temp_dir("exe_none");
        let lib = base.join("lib");
        write_file(&lib, "NoExeGame/data.txt", b"x");
        let (index, _) = scan_library(&lib, 4, None).unwrap();
        assert_eq!(index.games.len(), 1);
        assert!(index.games[0].exe_auto.is_none());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn ignores_cloud_saves_folder() {
        let base = temp_dir("cloudsaves");
        let lib = base.join("lib");
        write_file(&lib, "_CloudStageSaves/x.txt", b"x");
        write_file(&lib, "RealGame/RealGame.exe", b"MZ");
        let (index, _) = scan_library(&lib, 4, None).unwrap();
        assert_eq!(index.games.len(), 1);
        assert_eq!(index.games[0].folder, "RealGame");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn ignores_dot_dirs_and_loose_files() {
        let base = temp_dir("ignored");
        let lib = base.join("lib");
        write_file(&lib, ".git/config", b"x");
        write_file(&lib, "$RECYCLE.BIN/desktop.ini", b"x");
        write_file(&lib, "System Volume Information/tracking.log", b"x");
        write_file(&lib, "loose_file.txt", b"x");
        write_file(&lib, "RealGame/RealGame.exe", b"MZ");
        let (index, _) = scan_library(&lib, 4, None).unwrap();
        assert_eq!(index.games.len(), 1);
        assert_eq!(index.games[0].folder, "RealGame");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn duplicate_ids_get_suffix() {
        let base = temp_dir("dup_ids");
        let lib = base.join("lib");
        write_file(&lib, "Game A/game.exe", b"MZ");
        write_file(&lib, "Game_A/game.exe", b"MZ");
        let (index, _) = scan_library(&lib, 4, None).unwrap();
        let ids: Vec<&str> = index.games.iter().map(|g| g.id.as_str()).collect();
        assert!(ids.contains(&"game-a"));
        assert!(ids.contains(&"game-a-2"));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn nonexistent_root_errors() {
        let base = temp_dir("nofolder");
        let missing = base.join("does_not_exist");
        let err = scan_library(&missing, 4, None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("montada"), "mensagem deve mencionar a unidade: {}", msg);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn rescan_preserves_user_fields() {
        let base = temp_dir("rescan_keep");
        let lib = base.join("lib");
        write_file(&lib, "GameA/game.exe", b"MZ");
        write_file(&lib, "GameB/game.exe", b"MZ");
        let (mut index, _) = scan_library(&lib, 4, None).unwrap();
        set_exe_override(&mut index, "gamea", Some("game.exe")).unwrap();
        if let Some(g) = index.games.iter_mut().find(|g| g.id == "gameb") {
            g.save_paths = vec!["Saves".to_string()];
            g.cover = Some("cover.jpg".to_string());
            g.playtime_secs = 123;
        }
        fs::remove_dir_all(&lib.join("GameB")).unwrap();
        write_file(&lib, "GameC/game.exe", b"MZ");
        let (index2, report) = scan_library(&lib, 4, Some(&index)).unwrap();
        assert!(report.errors.is_empty());
        let a = index2.games.iter().find(|g| g.folder == "GameA").unwrap();
        assert_eq!(a.exe_override.as_deref(), Some("game.exe"));
        assert!(index2.games.iter().all(|g| g.folder != "GameB"));
        let c = index2.games.iter().find(|g| g.folder == "GameC").unwrap();
        assert!(c.exe_override.is_none());
        assert!(c.save_paths.is_empty());
        assert_eq!(c.playtime_secs, 0);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn rescan_clears_invalid_override_with_warning() {
        let base = temp_dir("rescan_clear");
        let lib = base.join("lib");
        write_file(&lib, "GameA/game.exe", b"MZ");
        let (mut index, _) = scan_library(&lib, 4, None).unwrap();
        set_exe_override(&mut index, "gamea", Some("deleted.exe")).unwrap();
        let (index2, report) = scan_library(&lib, 4, Some(&index)).unwrap();
        let a = index2.games.iter().find(|g| g.folder == "GameA").unwrap();
        assert!(a.exe_override.is_none(), "override inválido deve ser limpo");
        assert!(report.warnings.iter().any(|w| w.contains("deleted.exe") && w.contains("GameA")));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn crash_bandicoot_not_discarded() {
        let base = temp_dir("crash_bandi");
        let lib = base.join("lib");
        write_file(&lib, "Crash Bandicoot/CrashBandicoot.exe", b"MZ");
        let (index, _) = scan_library(&lib, 4, None).unwrap();
        assert_eq!(index.games[0].exe_auto.as_deref(), Some("CrashBandicoot.exe"));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn crash_handler_discarded_jogo_wins() {
        let base = temp_dir("crash_handler");
        let lib = base.join("lib");
        write_file(&lib, "Jogo/CrashHandler.exe", b"MZ");
        write_file(&lib, "Jogo/Jogo.exe", b"MZ");
        let (index, _) = scan_library(&lib, 4, None).unwrap();
        assert_eq!(index.games[0].exe_auto.as_deref(), Some("Jogo.exe"));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn never_discards_exe_matching_folder() {
        // "crashhandler.exe" começa com prefixo de descarte, mas o stem é igual
        // ao da pasta -> não é descartado.
        assert!(!is_discarded_exe_name("crashhandler.exe", "crashhandler", "crashhandler"));
        // "crashreport.exe" com pasta diferente -> é descartado.
        assert!(is_discarded_exe_name("crashreport.exe", "crashreport", "jogo"));
    }

    #[test]
    fn slugify_accents_and_collapse() {
        assert_eq!(slugify("São Paulo"), "sao-paulo");
        assert_eq!(slugify("Jogo!!!  Teste"), "jogo-teste");
        assert_eq!(slugify("日本"), "");
    }

    #[test]
    fn empty_id_gets_jogo_fallback() {
        let base = temp_dir("fallback_id");
        let lib = base.join("lib");
        write_file(&lib, "日本/data.txt", b"x");
        let (index, _) = scan_library(&lib, 4, None).unwrap();
        assert_eq!(index.games.len(), 1);
        assert_eq!(index.games[0].id, "jogo-1");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn stability_check_with_injectable_reader() {
        let mut seq_unstable = vec![
            FolderSnapshot {
                size_bytes: 100,
                file_count: 2,
            },
            FolderSnapshot {
                size_bytes: 200,
                file_count: 3,
            },
        ]
        .into_iter();
        let (snap, stable) =
            check_stability_with(|| Ok(seq_unstable.next().unwrap())).unwrap();
        assert!(!stable);
        assert_eq!(snap.size_bytes, 200);

        let mut seq_stable = vec![
            FolderSnapshot {
                size_bytes: 200,
                file_count: 3,
            },
            FolderSnapshot {
                size_bytes: 200,
                file_count: 3,
            },
        ]
        .into_iter();
        let (_, stable2) = check_stability_with(|| Ok(seq_stable.next().unwrap())).unwrap();
        assert!(stable2);
    }
}





