//! Conferência local x nuvem por GET com Range (blocos de 4 MiB) e exclusão segura da cópia
//! local fora do cache.
//!
//! A conferência usa exclusivamente o servidor WebDAV local (`CloudHttpClient`), nunca a
//! unidade montada. A exclusão só apaga arquivo por arquivo, nunca `remove_dir_all` nesta
//! exceção, e recusa caminhos proibidos.

use crate::cloud_http::{map_library_path_to_webdav, CloudHttpClient};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// Tamanho do bloco de leitura local x nuvem (4 MiB).
pub const VERIFY_BLOCK_SIZE: u64 = 4 * 1024 * 1024;
/// Máximo de arquivos conferidos ao mesmo tempo.
pub const VERIFY_PARALLEL_FILES: usize = 2;

/// Resultado da conferência de um arquivo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyStatus {
    Identical,
    Different,
    Error,
}

/// Resultado por arquivo, com o tamanho e a data local do momento da conferência.
#[derive(Debug, Clone)]
pub struct VerifyFileResult {
    pub rel: PathBuf,
    pub status: VerifyStatus,
    pub local_size: u64,
    pub local_modified: Option<SystemTime>,
    pub message: Option<String>,
}

/// Progresso emitido durante a conferência.
#[derive(Debug, Clone)]
pub struct VerifyProgress {
    pub files_done: u64,
    pub files_total: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub mb_per_s: f64,
    pub current_file: Option<String>,
}

/// Resultado completo da conferência (mantido apenas em memória pelo chamador).
#[derive(Debug, Clone)]
pub struct VerifyReport {
    pub files: Vec<VerifyFileResult>,
    pub identical: usize,
    pub different: usize,
    pub errors: usize,
    pub cancelled: bool,
    pub complete: bool,
    pub total_local_files: usize,
    pub total_bytes: u64,
}

impl VerifyReport {
    fn recompute(&mut self) {
        self.identical = self
            .files
            .iter()
            .filter(|f| f.status == VerifyStatus::Identical)
            .count();
        self.different = self
            .files
            .iter()
            .filter(|f| f.status == VerifyStatus::Different)
            .count();
        self.errors = self
            .files
            .iter()
            .filter(|f| f.status == VerifyStatus::Error)
            .count();
        self.total_bytes = self.files.iter().map(|f| f.local_size).sum();
        self.complete =
            !self.cancelled && self.errors == 0 && self.files.len() == self.total_local_files;
    }

    /// `true` só quando a conferência cobriu todos os arquivos locais e 100% são idênticos.
    pub fn all_identical(&self) -> bool {
        self.complete
            && !self.cancelled
            && self.errors == 0
            && self.different == 0
            && !self.files.is_empty()
            && self.files.len() == self.total_local_files
            && self
                .files
                .iter()
                .all(|f| f.status == VerifyStatus::Identical)
    }

    /// Mescla resultados de uma reconferência parcial (só os arquivos informados).
    pub fn merge_subset(&mut self, newer: &VerifyReport) {
        let mut index: HashMap<String, usize> = HashMap::new();
        for (i, f) in self.files.iter().enumerate() {
            index.insert(rel_key(&f.rel), i);
        }
        for f in &newer.files {
            let key = rel_key(&f.rel);
            match index.get(&key).copied() {
                Some(i) => self.files[i] = f.clone(),
                None => {
                    index.insert(key, self.files.len());
                    self.files.push(f.clone());
                }
            }
        }
        if newer.total_local_files > self.total_local_files {
            self.total_local_files = newer.total_local_files;
        }
        self.cancelled = newer.cancelled;
        self.files.sort_by(|a, b| rel_key(&a.rel).cmp(&rel_key(&b.rel)));
        self.recompute();
    }

    /// Arquivos classificados como diferentes.
    pub fn different_rels(&self) -> Vec<PathBuf> {
        self.files
            .iter()
            .filter(|f| f.status == VerifyStatus::Different)
            .map(|f| f.rel.clone())
            .collect()
    }
}

fn rel_key(rel: &Path) -> String {
    rel.to_string_lossy().replace('\\', "/")
}

fn file_result(
    rel: &Path,
    status: VerifyStatus,
    local_size: u64,
    local_modified: Option<SystemTime>,
    message: Option<String>,
) -> VerifyFileResult {
    VerifyFileResult {
        rel: rel.to_path_buf(),
        status,
        local_size,
        local_modified,
        message,
    }
}

/// Detecta symlinks, junctions e outros reparse points sem segui-los.
fn is_link_like(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

fn collect_local_files(origem: &Path) -> Result<Vec<(PathBuf, u64)>, String> {
    if !fs::metadata(origem).map(|m| m.is_dir()).unwrap_or(false) {
        return Err(format!("pasta de origem não existe: {}", origem.display()));
    }
    let mut out = Vec::new();
    let mut stack = vec![origem.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|e| format!("erro lendo {}: {}", dir.display(), e))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if is_link_like(&meta) {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                if let Ok(rel) = path.strip_prefix(origem) {
                    out.push((rel.to_path_buf(), meta.len()));
                }
            }
        }
    }
    out.sort_by(|a, b| rel_key(&a.0).cmp(&rel_key(&b.0)));
    Ok(out)
}

struct VerifyJob {
    rel: PathBuf,
    local_path: PathBuf,
    dav_path: Result<String, String>,
    size_hint: u64,
}

struct VerifyShared {
    queue: Mutex<VecDeque<VerifyJob>>,
    results: Mutex<Vec<VerifyFileResult>>,
    files_done: AtomicU64,
    bytes_done: AtomicU64,
    active_workers: AtomicUsize,
    current_files: Mutex<Vec<Option<String>>>,
}

/// Confere todos os arquivos locais de `origem` contra `library_root/<pasta_na_nuvem>`.
pub fn verify_game(
    client: &CloudHttpClient,
    origem: &Path,
    library_root: &Path,
    pasta_na_nuvem: &str,
    cancel: Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(&VerifyProgress),
) -> Result<VerifyReport, String> {
    verify_game_files(
        client,
        origem,
        library_root,
        pasta_na_nuvem,
        None,
        cancel,
        on_progress,
    )
}

/// Igual a `verify_game`, mas limitada aos arquivos em `only_rels` (reconferência dos reenviados).
pub fn verify_game_files(
    client: &CloudHttpClient,
    origem: &Path,
    library_root: &Path,
    pasta_na_nuvem: &str,
    only_rels: Option<&[PathBuf]>,
    cancel: Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(&VerifyProgress),
) -> Result<VerifyReport, String> {
    let all_local = collect_local_files(origem)?;
    let total_local_files = all_local.len();
    let only_set: Option<HashSet<String>> =
        only_rels.map(|rels| rels.iter().map(|r| rel_key(r)).collect());

    let mut jobs: Vec<VerifyJob> = Vec::new();
    let mut pre_results: Vec<VerifyFileResult> = Vec::new();
    for (rel, size) in &all_local {
        let key = rel_key(rel);
        if let Some(filter) = &only_set {
            if !filter.contains(&key) {
                continue;
            }
        }
        let dav = map_library_path_to_webdav(library_root, &Path::new(pasta_na_nuvem).join(rel));
        jobs.push(VerifyJob {
            rel: rel.clone(),
            local_path: origem.join(rel),
            dav_path: dav,
            size_hint: *size,
        });
    }
    if let (Some(filter), Some(rels)) = (&only_set, only_rels) {
        for r in rels {
            let key = rel_key(r);
            let present = jobs.iter().any(|j| rel_key(&j.rel) == key)
                || pre_results.iter().any(|p| rel_key(&p.rel) == key);
            if !present && filter.contains(&key) {
                pre_results.push(file_result(
                    r,
                    VerifyStatus::Error,
                    0,
                    None,
                    Some("arquivo não encontrado na origem".to_string()),
                ));
            }
        }
    }

    let job_count = jobs.len();
    let pre_count = pre_results.len();
    let total_files = (job_count + pre_count) as u64;
    let total_bytes_progress: u64 = jobs.iter().map(|j| j.size_hint).sum();
    let n_workers = VERIFY_PARALLEL_FILES.min(job_count);

    let shared = Arc::new(VerifyShared {
        queue: Mutex::new(jobs.into_iter().collect()),
        results: Mutex::new(Vec::new()),
        files_done: AtomicU64::new(pre_count as u64),
        bytes_done: AtomicU64::new(0),
        active_workers: AtomicUsize::new(n_workers),
        current_files: Mutex::new(vec![None; n_workers]),
    });

    let start = Instant::now();
    let mut last_time = start;
    let mut last_bytes = 0u64;
    let mut ema = 0.0f64;
    let mut first_sample = true;

    if n_workers > 0 {
        std::thread::scope(|scope| {
            for worker_id in 0..n_workers {
                let shared = Arc::clone(&shared);
                let cancel = Arc::clone(&cancel);
                scope.spawn(move || {
                    loop {
                        if cancel.load(Ordering::SeqCst) {
                            break;
                        }
                        let job = {
                            let mut q = match shared.queue.lock() {
                                Ok(g) => g,
                                Err(_) => break,
                            };
                            q.pop_front()
                        };
                        let Some(job) = job else {
                            break;
                        };
                        let key = rel_key(&job.rel);
                        if let Ok(mut cur) = shared.current_files.lock() {
                            if let Some(slot) = cur.get_mut(worker_id) {
                                *slot = Some(key);
                            }
                        }
                        let res = verify_one(client, &job, &cancel, &shared);
                        if let Ok(mut cur) = shared.current_files.lock() {
                            if let Some(slot) = cur.get_mut(worker_id) {
                                *slot = None;
                            }
                        }
                        shared.files_done.fetch_add(1, Ordering::SeqCst);
                        if let Ok(mut results) = shared.results.lock() {
                            results.push(res);
                        }
                    }
                    shared.active_workers.fetch_sub(1, Ordering::SeqCst);
                });
            }

            loop {
                let active = shared.active_workers.load(Ordering::SeqCst);
                let done = shared.bytes_done.load(Ordering::SeqCst);
                let now = Instant::now();
                if now.duration_since(last_time) >= Duration::from_millis(100) || active == 0 {
                    let dt = now.duration_since(last_time).as_secs_f64();
                    let delta = done.saturating_sub(last_bytes);
                    let inst_mb = if dt > 0.0 {
                        (delta as f64 / dt) / (1024.0 * 1024.0)
                    } else {
                        0.0
                    };
                    if first_sample {
                        ema = inst_mb;
                        first_sample = false;
                    } else {
                        ema = 0.25 * inst_mb + 0.75 * ema;
                    }
                    let cur = shared
                        .current_files
                        .lock()
                        .ok()
                        .and_then(|v| v.iter().filter_map(|x| x.clone()).next());
                    on_progress(&VerifyProgress {
                        files_done: shared.files_done.load(Ordering::SeqCst),
                        files_total: total_files,
                        bytes_done: done,
                        bytes_total: total_bytes_progress.max(done),
                        mb_per_s: ema,
                        current_file: cur,
                    });
                    last_time = now;
                    last_bytes = done;
                }
                if active == 0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
        });
    } else {
        on_progress(&VerifyProgress {
            files_done: 0,
            files_total: total_files,
            bytes_done: 0,
            bytes_total: total_bytes_progress,
            mb_per_s: 0.0,
            current_file: None,
        });
    }

    let mut files = pre_results;
    if let Ok(results) = shared.results.lock() {
        files.extend(results.iter().cloned());
    }
    files.sort_by(|a, b| rel_key(&a.rel).cmp(&rel_key(&b.rel)));

    let mut report = VerifyReport {
        files,
        identical: 0,
        different: 0,
        errors: 0,
        cancelled: cancel.load(Ordering::SeqCst),
        complete: false,
        total_local_files,
        total_bytes: 0,
    };
    report.recompute();
    Ok(report)
}

fn verify_one(
    client: &CloudHttpClient,
    job: &VerifyJob,
    cancel: &AtomicBool,
    shared: &VerifyShared,
) -> VerifyFileResult {
    let dav_path = match &job.dav_path {
        Ok(p) => p.clone(),
        Err(e) => {
            return file_result(&job.rel, VerifyStatus::Error, 0, None, Some(e.clone()));
        }
    };

    let meta = match fs::metadata(&job.local_path) {
        Ok(m) if m.is_file() => m,
        Ok(_) => {
            return file_result(
                &job.rel,
                VerifyStatus::Error,
                0,
                None,
                Some("origem não é um arquivo".to_string()),
            );
        }
        Err(e) => {
            return file_result(
                &job.rel,
                VerifyStatus::Error,
                0,
                None,
                Some(format!("erro lendo arquivo local: {}", e)),
            );
        }
    };
    let local_size = meta.len();
    let local_modified = meta.modified().ok();

    let (remote_size, _remote_mtime) = match client.head(&dav_path) {
        Ok(Some(v)) => v,
        Ok(None) => {
            return file_result(
                &job.rel,
                VerifyStatus::Different,
                local_size,
                local_modified,
                Some("faltando na nuvem".to_string()),
            );
        }
        Err(e) => {
            return file_result(
                &job.rel,
                VerifyStatus::Error,
                local_size,
                local_modified,
                Some(e),
            );
        }
    };
    if remote_size != local_size {
        return file_result(
            &job.rel,
            VerifyStatus::Different,
            local_size,
            local_modified,
            Some(format!(
                "tamanho diferente (local {} B, nuvem {} B)",
                local_size, remote_size
            )),
        );
    }

    let mut file = match fs::File::open(&job.local_path) {
        Ok(f) => f,
        Err(e) => {
            return file_result(
                &job.rel,
                VerifyStatus::Error,
                local_size,
                local_modified,
                Some(format!("erro abrindo arquivo local: {}", e)),
            );
        }
    };

    let mut offset = 0u64;
    while offset < local_size {
        if cancel.load(Ordering::SeqCst) {
            return file_result(
                &job.rel,
                VerifyStatus::Error,
                local_size,
                local_modified,
                Some("conferência cancelada".to_string()),
            );
        }
        let block_len = VERIFY_BLOCK_SIZE.min(local_size - offset);
        let mut local_buf = vec![0u8; block_len as usize];
        if let Err(e) = file.read_exact(&mut local_buf) {
            return file_result(
                &job.rel,
                VerifyStatus::Error,
                local_size,
                local_modified,
                Some(format!("erro lendo arquivo local: {}", e)),
            );
        }
        let remote_buf = match client.get_range(&dav_path, offset, block_len) {
            Ok(b) => b,
            Err(e) => {
                return file_result(
                    &job.rel,
                    VerifyStatus::Error,
                    local_size,
                    local_modified,
                    Some(e),
                );
            }
        };
        if remote_buf.len() as u64 != block_len {
            return file_result(
                &job.rel,
                VerifyStatus::Different,
                local_size,
                local_modified,
                Some(format!(
                    "tamanho do bloco divergiu na nuvem (offset {}: local {} B, nuvem {} B)",
                    offset,
                    block_len,
                    remote_buf.len()
                )),
            );
        }
        if let Some(pos) = local_buf
            .iter()
            .zip(remote_buf.iter())
            .position(|(a, b)| a != b)
        {
            return file_result(
                &job.rel,
                VerifyStatus::Different,
                local_size,
                local_modified,
                Some(format!(
                    "conteúdo diferente a partir do byte {}",
                    offset + pos as u64
                )),
            );
        }
        shared.bytes_done.fetch_add(block_len, Ordering::SeqCst);
        offset += block_len;
    }

    file_result(&job.rel, VerifyStatus::Identical, local_size, local_modified, None)
}

/// Arquivo mantido na exclusão, com o motivo.
#[derive(Debug, Clone)]
pub struct DeleteKeptItem {
    pub rel: String,
    pub reason: String,
}

/// Resultado da exclusão da cópia local fora do cache.
#[derive(Debug, Clone, Default)]
pub struct DeleteCopyReport {
    pub deleted: usize,
    pub kept: usize,
    pub deleted_bytes: u64,
    pub removed_dirs: usize,
    pub kept_items: Vec<DeleteKeptItem>,
    pub skipped_links: Vec<String>,
}

fn norm_ci_parts(p: &Path) -> Vec<String> {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    abs.components()
        .filter_map(|c| match c {
            Component::CurDir => None,
            Component::RootDir => Some("/".to_string()),
            Component::Prefix(pref) => {
                let raw = pref.as_os_str().to_string_lossy();
                let stripped = raw
                    .strip_prefix(r"\\?\UNC\")
                    .map(|r| format!(r"\\{}", r))
                    .or_else(|| raw.strip_prefix(r"\\?\").map(|s| s.to_string()))
                    .unwrap_or_else(|| raw.into_owned());
                Some(stripped.to_lowercase())
            }
            other => Some(other.as_os_str().to_string_lossy().to_lowercase()),
        })
        .collect()
}

fn normal_component_count(p: &Path) -> usize {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    abs.components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .count()
}

fn system_protected_roots() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let defaults = [
        (r"C:\Windows", "SystemRoot"),
        (r"C:\Program Files", "ProgramFiles"),
        (r"C:\Program Files (x86)", "ProgramFiles(x86)"),
        (r"C:\ProgramData", "ProgramData"),
    ];
    for (default, env_key) in defaults {
        roots.push(PathBuf::from(default));
        if let Ok(val) = std::env::var(env_key) {
            let t = val.trim();
            if !t.is_empty() {
                roots.push(PathBuf::from(t));
            }
        }
    }
    roots
}

fn current_profile_dir() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("USERPROFILE") {
        let t = p.trim();
        if !t.is_empty() {
            return Some(PathBuf::from(t));
        }
    }
    if let (Ok(drive), Ok(home)) = (std::env::var("HOMEDRIVE"), std::env::var("HOMEPATH")) {
        let combined = format!("{}{}", drive, home);
        if !combined.trim().is_empty() {
            return Some(PathBuf::from(combined));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let t = home.trim();
        if !t.is_empty() {
            return Some(PathBuf::from(t));
        }
    }
    None
}

/// Recusa caminhos proibidos para a exclusão da cópia local (comparação sem caixa e sem barra final).
pub fn validate_delete_folder(
    origem: &Path,
    library_root: &Path,
    cache_root: &Path,
    profile_override: Option<&Path>,
) -> Result<(), String> {
    if origem
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err("Recusado: caminho com '..' não é permitido para exclusão.".to_string());
    }
    let normal_count = normal_component_count(origem);
    if normal_count == 0 {
        return Err("Recusado: a raiz de um disco não pode ser apagada.".to_string());
    }
    if normal_count < 2 {
        return Err(
            "Recusado: a pasta precisa ter pelo menos 2 níveis abaixo da raiz do disco.".to_string(),
        );
    }
    let src = norm_ci_parts(origem);
    if src.is_empty() {
        return Err("Recusado: caminho inválido para exclusão.".to_string());
    }

    let overlaps = |root: &Path| -> bool {
        let rp = norm_ci_parts(root);
        if rp.is_empty() {
            return false;
        }
        src.starts_with(&rp) || rp.starts_with(&src)
    };

    if overlaps(library_root) {
        return Err("Recusado: a pasta contém ou está dentro do library_root.".to_string());
    }
    if overlaps(cache_root) {
        return Err("Recusado: a pasta contém ou está dentro do cache_root.".to_string());
    }
    for root in system_protected_roots() {
        if overlaps(&root) {
            return Err("Recusado: a pasta contém ou está dentro de uma pasta do sistema.".to_string());
        }
    }

    let profile = profile_override
        .map(|p| p.to_path_buf())
        .or_else(current_profile_dir);
    if let Some(prof) = profile {
        let prof_parts = norm_ci_parts(&prof);
        if !prof_parts.is_empty() {
            if src == prof_parts {
                return Err("Recusado: a pasta do perfil do usuário não pode ser apagada.".to_string());
            }
            let protected_names = [
                "desktop",
                "documents",
                "documentos",
                "downloads",
                "pictures",
                "imagens",
                "music",
                "musicas",
                "músicas",
                "videos",
                "vídeos",
                "area de trabalho",
                "área de trabalho",
            ];
            for name in protected_names {
                let child_parts: Vec<String> = prof_parts
                    .iter()
                    .cloned()
                    .chain(std::iter::once(name.to_string()))
                    .collect();
                if src.starts_with(&child_parts) || child_parts.starts_with(&src) {
                    return Err(
                        "Recusado: a pasta do perfil do usuário e suas pastas de primeiro nível não podem ser apagadas."
                            .to_string(),
                    );
                }
            }
        }
    }
    Ok(())
}

/// Apaga, arquivo por arquivo, a cópia local conferida (`VerifyReport`).
///
/// - Arquivo por arquivo (nunca `remove_dir_all`) e depois só remove pastas vazias.
/// - Só apaga arquivos conferidos como idênticos e cujo tamanho e data continuem iguais aos da
///   conferência; alterados, não conferidos ou com falha ficam e são reportados.
/// - Não segue symlinks/junctions (pula e reporta).
pub fn delete_verified_copy(
    origem: &Path,
    library_root: &Path,
    cache_root: &Path,
    profile_override: Option<&Path>,
    verification: &VerifyReport,
) -> Result<DeleteCopyReport, String> {
    validate_delete_folder(origem, library_root, cache_root, profile_override)?;
    if !verification.all_identical() {
        return Err(
            "A conferência precisa estar completa e 100% idêntica para apagar a cópia local."
                .to_string(),
        );
    }
    if !fs::metadata(origem).map(|m| m.is_dir()).unwrap_or(false) {
        return Err(format!("pasta de origem não encontrada: {}", origem.display()));
    }

    let mut verified: HashMap<String, &VerifyFileResult> = HashMap::new();
    for f in &verification.files {
        verified.insert(rel_key(&f.rel), f);
    }

    let mut report = DeleteCopyReport::default();
    let mut files_to_try: Vec<(PathBuf, PathBuf, fs::Metadata)> = Vec::new();
    let mut dirs: Vec<(PathBuf, usize)> = vec![(origem.to_path_buf(), 0)];
    let mut stack: Vec<(PathBuf, usize)> = vec![(origem.to_path_buf(), 0)];

    while let Some((dir, depth)) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) => {
                report.kept_items.push(DeleteKeptItem {
                    rel: rel_key(dir.strip_prefix(origem).unwrap_or(dir.as_path())),
                    reason: format!("erro lendo pasta (nada foi apagado nela): {}", e),
                });
                continue;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            // symlink_metadata não segue links/junctions.
            let meta = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(e) => {
                    report.kept += 1;
                    report.kept_items.push(DeleteKeptItem {
                        rel: rel_key(path.strip_prefix(origem).unwrap_or(path.as_path())),
                        reason: format!("erro lendo metadados: {}", e),
                    });
                    continue;
                }
            };
            let rel = match path.strip_prefix(origem) {
                Ok(r) => r.to_path_buf(),
                Err(_) => continue,
            };
            if is_link_like(&meta) {
                report.skipped_links.push(rel_key(&rel));
                continue;
            }
            if meta.is_dir() {
                dirs.push((path.clone(), depth + 1));
                stack.push((path, depth + 1));
            } else if meta.is_file() {
                files_to_try.push((path, rel, meta));
            }
        }
    }

    for (path, rel, meta) in files_to_try {
        let key = rel_key(&rel);
        let Some(rec) = verified.get(&key) else {
            report.kept += 1;
            report.kept_items.push(DeleteKeptItem {
                rel: key,
                reason: "arquivo não conferido".to_string(),
            });
            continue;
        };
        if rec.status != VerifyStatus::Identical {
            report.kept += 1;
            report.kept_items.push(DeleteKeptItem {
                rel: key,
                reason: "arquivo não idêntico na conferência".to_string(),
            });
            continue;
        }
        let same_size = meta.len() == rec.local_size;
        let cur_modified = meta.modified().ok();
        let same_time = match (cur_modified.as_ref(), rec.local_modified.as_ref()) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        };
        if !same_size || !same_time {
            report.kept += 1;
            report.kept_items.push(DeleteKeptItem {
                rel: key,
                reason: "alterado depois da conferência".to_string(),
            });
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => {
                report.deleted += 1;
                report.deleted_bytes = report.deleted_bytes.saturating_add(meta.len());
            }
            Err(e) => {
                report.kept += 1;
                report.kept_items.push(DeleteKeptItem {
                    rel: key,
                    reason: format!("falha ao apagar: {}", e),
                });
            }
        }
    }

    // Só remove pastas vazias, das mais profundas para a raiz da cópia.
    dirs.sort_by(|a, b| b.1.cmp(&a.1));
    for (dir, _depth) in dirs {
        let empty = match fs::read_dir(&dir) {
            Ok(mut it) => it.next().is_none(),
            Err(_) => false,
        };
        if !empty {
            continue;
        }
        if fs::remove_dir(&dir).is_ok() {
            report.removed_dirs += 1;
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud_http::tests::FakeDavServer;
    use std::time::UNIX_EPOCH;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "cloudstage_verify_test_{}_{}_{}",
            tag,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn report_for(origin: &Path, rels: &[&str]) -> VerifyReport {
        let mut files = Vec::new();
        for r in rels {
            let p = origin.join(r);
            let meta = fs::metadata(&p).unwrap();
            files.push(VerifyFileResult {
                rel: PathBuf::from(r),
                status: VerifyStatus::Identical,
                local_size: meta.len(),
                local_modified: meta.modified().ok(),
                message: None,
            });
        }
        let total_local_files = files.len();
        let mut rep = VerifyReport {
            files,
            identical: 0,
            different: 0,
            errors: 0,
            cancelled: false,
            complete: false,
            total_local_files,
            total_bytes: 0,
        };
        rep.recompute();
        rep
    }

    #[test]
    fn verify_detects_same_size_content_difference() {
        let srv = FakeDavServer::start("tokv1");
        {
            let mut st = srv.state.lock().unwrap();
            st.files
                .insert("/Jogos/GameV/ok.bin".to_string(), b"AAAA".to_vec());
            st.files
                .insert("/Jogos/GameV/diff.bin".to_string(), b"BBBB".to_vec());
        }
        let client = srv.client("tokv1");
        let base = temp_dir("diff");
        let src = base.join("GameV");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("ok.bin"), b"AAAA").unwrap();
        fs::write(src.join("diff.bin"), b"XXXX").unwrap();

        let rep = verify_game(
            &client,
            &src,
            Path::new(r"T:\Jogos"),
            "GameV",
            Arc::new(AtomicBool::new(false)),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(rep.identical, 1);
        assert_eq!(rep.different, 1);
        assert_eq!(rep.errors, 0);
        assert!(!rep.all_identical());
        let diff = rep
            .files
            .iter()
            .find(|f| rel_key(&f.rel) == "diff.bin")
            .unwrap();
        assert_eq!(diff.status, VerifyStatus::Different);
        assert_eq!(diff.local_size, 4);
        assert!(diff
            .message
            .as_deref()
            .unwrap_or("")
            .contains("conteúdo diferente"));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn verify_reads_ranges_in_4mib_blocks() {
        let srv = FakeDavServer::start("tokv2");
        let big_len = 9 * 1024 * 1024 + 100;
        let payload = vec![b'Q'; big_len];
        {
            let mut st = srv.state.lock().unwrap();
            st.files
                .insert("/Jogos/GameBig/big.bin".to_string(), payload.clone());
        }
        let client = srv.client("tokv2");
        let base = temp_dir("blocks");
        let src = base.join("GameBig");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("big.bin"), &payload).unwrap();

        let rep = verify_game(
            &client,
            &src,
            Path::new(r"T:\Jogos"),
            "GameBig",
            Arc::new(AtomicBool::new(false)),
            &mut |_| {},
        )
        .unwrap();
        assert!(rep.all_identical());

        let headers: Vec<String> = {
            let st = srv.state.lock().unwrap();
            st.range_requests
                .iter()
                .filter(|(p, _)| p == "/Jogos/GameBig/big.bin")
                .map(|(_, h)| h.clone())
                .collect()
        };
        assert_eq!(headers.len(), 3, "esperado 3 blocos de Range: {:?}", headers);
        assert_eq!(headers[0], "bytes=0-4194303");
        assert_eq!(headers[1], "bytes=4194304-8388607");
        assert_eq!(headers[2], format!("bytes=8388608-{}", big_len - 1));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn delete_only_verified_and_unchanged_files() {
        let base = temp_dir("del_ok");
        let origin = base.join("MinhaCopia").join("GameCopy");
        let lib = base.join("lib");
        let cache = base.join("cache");
        fs::create_dir_all(origin.join("sub")).unwrap();
        fs::write(origin.join("a.bin"), b"aaa").unwrap();
        fs::write(origin.join("sub").join("b.bin"), b"bbb").unwrap();
        fs::write(origin.join("nao_conferido.bin"), b"ccc").unwrap();
        let rep = report_for(&origin, &["a.bin", "sub/b.bin"]);

        let del =
            delete_verified_copy(&origin, &lib, &cache, Some(Path::new(r"C:\PerfilDeTeste")), &rep)
                .unwrap();
        assert_eq!(del.deleted, 2);
        assert_eq!(del.kept, 1);
        assert_eq!(del.deleted_bytes, 6);
        assert!(!origin.join("a.bin").exists());
        assert!(!origin.join("sub").join("b.bin").exists());
        assert!(origin.join("nao_conferido.bin").exists());
        assert!(
            !origin.join("sub").exists(),
            "pasta vazia deveria ter sido removida"
        );
        assert!(origin.exists(), "pasta de origem não vazia permanece");
        assert!(del
            .kept_items
            .iter()
            .any(|k| k.rel == "nao_conferido.bin" && k.reason.contains("não conferido")));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn delete_keeps_file_modified_after_verify() {
        let base = temp_dir("del_mod");
        let origin = base.join("GameMod");
        let lib = base.join("lib");
        let cache = base.join("cache");
        fs::create_dir_all(&origin).unwrap();
        fs::write(origin.join("a.bin"), b"aaa").unwrap();
        fs::write(origin.join("b.bin"), b"bbb").unwrap();
        let rep = report_for(&origin, &["a.bin", "b.bin"]);

        // Altera a data de a.bin depois da conferência.
        let new_time = SystemTime::now() + Duration::from_secs(120);
        {
            let f = fs::OpenOptions::new()
                .write(true)
                .open(origin.join("a.bin"))
                .unwrap();
            let _ = f.set_modified(new_time);
        }
        let del = delete_verified_copy(&origin, &lib, &cache, None, &rep).unwrap();
        assert_eq!(del.deleted, 1);
        assert_eq!(del.kept, 1);
        assert!(
            origin.join("a.bin").exists(),
            "arquivo alterado deve ser mantido"
        );
        assert!(!origin.join("b.bin").exists());
        assert!(del
            .kept_items
            .iter()
            .any(|k| k.rel == "a.bin" && k.reason.contains("alterado")));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn delete_removes_only_empty_dirs() {
        let base = temp_dir("del_dirs");
        let origin = base.join("GameDirs");
        let lib = base.join("lib");
        let cache = base.join("cache");
        fs::create_dir_all(origin.join("vazia")).unwrap();
        fs::create_dir_all(origin.join("cheia")).unwrap();
        fs::write(origin.join("a.bin"), b"a").unwrap();
        fs::write(origin.join("cheia").join("nao_conferido.bin"), b"b").unwrap();
        let rep = report_for(&origin, &["a.bin"]);

        let del = delete_verified_copy(&origin, &lib, &cache, None, &rep).unwrap();
        assert_eq!(del.deleted, 1);
        assert_eq!(del.kept, 1);
        assert!(!origin.join("vazia").exists());
        assert!(origin.join("cheia").exists());
        assert!(origin.join("cheia").join("nao_conferido.bin").exists());
        assert!(origin.exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn delete_refuses_forbidden_paths() {
        let lib = Path::new(r"C:\Games\Jogos");
        let cache = Path::new(r"C:\Games\Cache");
        let profile = Path::new(r"C:\Users\Teste");
        let check = |p: &str| validate_delete_folder(Path::new(p), lib, cache, Some(profile));

        assert!(check(r"C:\").is_err(), "raiz de disco");
        assert!(check(r"C:\Nivel1").is_err(), "menos de 2 níveis");
        assert!(check(r"C:\Games\Jogos").is_err(), "library_root");
        assert!(check(r"C:\Games\Jogos\Sub").is_err(), "dentro do library_root");
        assert!(check(r"C:\Games\Cache").is_err(), "cache_root");
        assert!(check(r"C:\Games\Cache\Game").is_err(), "dentro do cache_root");
        assert!(check(r"C:\Games\Jogos\..\Cache").is_err(), "caminho com ..");
        assert!(check(r"C:\Games").is_err(), "pai de library_root");
        // Pai de library_root com 2+ níveis: recusa por conter o library_root.
        let lib_nested = Path::new(r"C:\Games\Jogos\Biblioteca");
        assert!(
            validate_delete_folder(Path::new(r"C:\Games\Jogos"), lib_nested, cache, Some(profile))
                .is_err(),
            "pai de library_root com 2 níveis"
        );
        assert!(check(r"C:\Windows").is_err(), "pasta do sistema");
        assert!(check(r"C:\Windows\System32").is_err(), "dentro do sistema");
        assert!(check(r"C:\Program Files\App").is_err(), "Program Files");
        assert!(
            check(r"C:\Program Files (x86)\App").is_err(),
            "Program Files (x86)"
        );
        assert!(check(r"C:\ProgramData\App").is_err(), "ProgramData");
        assert!(check(r"C:\Users\Teste").is_err(), "pasta do perfil");
        assert!(check(r"C:\Users\Teste\Desktop").is_err(), "Desktop");
        assert!(check(r"C:\Users\Teste\Desktop\Jogo").is_err(), "dentro do Desktop");
        assert!(check(r"C:\Users\Teste\Documents").is_err(), "Documentos");
        assert!(check(r"C:\Users\Teste\Documents\Jogo").is_err(), "dentro de Documentos");
        assert!(check(r"C:\Users\Teste\Downloads\Jogo").is_err(), "Downloads");
        assert!(check(r"C:\Users\Teste\Pictures\Jogo").is_err(), "Imagens");
        assert!(check(r"C:\Users\Teste\Music\Jogo").is_err(), "Músicas");
        assert!(check(r"C:\Users\Teste\Videos\Jogo").is_err(), "Vídeos");

        // Caminho válido: 2+ níveis, fora de tudo; comparação sem caixa e sem barra final.
        assert!(check(r"C:\MeusJogos\JogoA").is_ok());
        assert!(check(r"c:\meusjogos\jogoa\").is_ok());
        assert!(
            validate_delete_folder(Path::new(r"c:\GAMES\jogos\"), lib, cache, Some(profile))
                .is_err()
        );
    }

    #[allow(dead_code)]
    struct DeleteLock {
        #[cfg(windows)]
        _file: fs::File,
        #[cfg(not(windows))]
        dir: PathBuf,
    }

    #[cfg(windows)]
    fn lock_file_for_delete(path: &Path) -> DeleteLock {
        use std::os::windows::fs::OpenOptionsExt;
        let file = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path)
            .unwrap();
        DeleteLock { _file: file }
    }

    #[cfg(not(windows))]
    fn lock_file_for_delete(path: &Path) -> DeleteLock {
        use std::os::unix::fs::PermissionsExt;
        let dir = path.parent().unwrap().to_path_buf();
        let mut perms = fs::metadata(&dir).unwrap().permissions();
        perms.set_mode(0o555);
        fs::set_permissions(&dir, perms).unwrap();
        DeleteLock { dir }
    }

    impl Drop for DeleteLock {
        fn drop(&mut self) {
            #[cfg(not(windows))]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = fs::metadata(&self.dir) {
                    let mut perms = meta.permissions();
                    perms.set_mode(0o755);
                    let _ = fs::set_permissions(&self.dir, perms);
                }
            }
        }
    }

    #[test]
    fn delete_failure_continues_with_others() {
        let base = temp_dir("del_fail");
        let origin = base.join("GameFail");
        let lib = base.join("lib");
        let cache = base.join("cache");
        fs::create_dir_all(&origin).unwrap();
        fs::write(origin.join("a.bin"), b"aaa").unwrap();
        fs::write(origin.join("b.bin"), b"bbb").unwrap();
        fs::write(origin.join("c.bin"), b"ccc").unwrap();
        let rep = report_for(&origin, &["a.bin", "b.bin", "c.bin"]);

        let lock = lock_file_for_delete(&origin.join("a.bin"));
        let del = delete_verified_copy(&origin, &lib, &cache, None, &rep).unwrap();
        drop(lock);

        assert_eq!(del.deleted, 2);
        assert_eq!(del.kept, 1);
        assert!(origin.join("a.bin").exists());
        assert!(!origin.join("b.bin").exists());
        assert!(!origin.join("c.bin").exists());
        assert!(del
            .kept_items
            .iter()
            .any(|k| k.rel == "a.bin" && k.reason.contains("falha ao apagar")));
        fs::remove_dir_all(&base).unwrap();
    }

    fn create_test_link(link: &Path, target: &Path) -> bool {
        #[cfg(windows)]
        {
            // Junction via mklink /J funciona sem privilégio de administrador.
            use std::os::windows::process::CommandExt;
            let line = format!("mklink /J \"{}\" \"{}\"", link.display(), target.display());
            let status = std::process::Command::new("cmd")
                .arg("/C")
                .raw_arg(line)
                .status();
            if matches!(status, Ok(s) if s.success()) {
                return true;
            }
            std::os::windows::fs::symlink_dir(target, link).is_ok()
        }
        #[cfg(not(windows))]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
    }

    #[test]
    fn delete_skips_symlinks_and_junctions() {
        let base = temp_dir("del_link");
        let origin = base.join("GameLink");
        let outside = base.join("Fora");
        let lib = base.join("lib");
        let cache = base.join("cache");
        fs::create_dir_all(&origin).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(origin.join("a.bin"), b"a").unwrap();
        fs::write(outside.join("alvo.bin"), b"alvo").unwrap();
        let link = origin.join("link_fora");
        if !create_test_link(&link, &outside) {
            fs::remove_dir_all(&base).unwrap();
            return;
        }
        let rep = report_for(&origin, &["a.bin"]);

        let del = delete_verified_copy(&origin, &lib, &cache, None, &rep).unwrap();
        assert_eq!(del.deleted, 1);
        assert_eq!(del.kept, 0);
        assert!(
            del.skipped_links.iter().any(|s| s == "link_fora"),
            "link deveria ser reportado: {:?}",
            del.skipped_links
        );
        assert!(
            outside.join("alvo.bin").exists(),
            "não pode apagar o alvo do link"
        );
        assert!(!origin.join("a.bin").exists());
        assert!(link.exists(), "o link/junction não é seguido nem removido");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn auto_delete_does_not_run_with_any_difference() {
        let srv = FakeDavServer::start("tokv3");
        {
            let mut st = srv.state.lock().unwrap();
            st.files
                .insert("/Jogos/GameAuto/ok.bin".to_string(), b"AAAA".to_vec());
            st.files
                .insert("/Jogos/GameAuto/diff.bin".to_string(), b"BBBB".to_vec());
        }
        let client = srv.client("tokv3");
        let base = temp_dir("auto_diff");
        let origin = base.join("GameAuto");
        fs::create_dir_all(&origin).unwrap();
        fs::write(origin.join("ok.bin"), b"AAAA").unwrap();
        fs::write(origin.join("diff.bin"), b"XXXX").unwrap();

        let rep = verify_game(
            &client,
            &origin,
            Path::new(r"T:\Jogos"),
            "GameAuto",
            Arc::new(AtomicBool::new(false)),
            &mut |_| {},
        )
        .unwrap();
        assert!(
            !rep.all_identical(),
            "com diferença não pode ser considerada 100% idêntica"
        );
        let res = delete_verified_copy(
            &origin,
            Path::new(r"T:\Jogos"),
            Path::new(r"T:\JogosCache"),
            None,
            &rep,
        );
        assert!(
            res.is_err(),
            "exclusão automática deve ser recusada com qualquer diferença"
        );
        assert!(origin.join("ok.bin").exists());
        assert!(origin.join("diff.bin").exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn verify_reports_server_ignoring_range() {
        let srv = FakeDavServer::start("tokv4");
        {
            let mut st = srv.state.lock().unwrap();
            st.ignore_range = true;
            st.files
                .insert("/Jogos/GameIgn/a.bin".to_string(), b"AAAA".to_vec());
        }
        let client = srv.client("tokv4");
        let base = temp_dir("ign_range");
        let src = base.join("GameIgn");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.bin"), b"AAAA").unwrap();

        let rep = verify_game(
            &client,
            &src,
            Path::new(r"T:\Jogos"),
            "GameIgn",
            Arc::new(AtomicBool::new(false)),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(rep.errors, 1);
        assert!(!rep.all_identical());
        let f = rep
            .files
            .iter()
            .find(|f| rel_key(&f.rel) == "a.bin")
            .unwrap();
        assert!(
            f.message
                .as_deref()
                .unwrap_or("")
                .contains("ignorou o Range"),
            "mensagem do erro: {:?}",
            f.message
        );
        fs::remove_dir_all(&base).unwrap();
    }
}
