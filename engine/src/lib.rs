//! cloudstage_engine — motor de cópia paralela do CloudStage Launcher.
//!
//! Passo 1: copiar uma árvore de diretórios da unidade de nuvem (TeleDisco, `T:`)
//! para o SSD local, com verificação incremental, escrita atômica (`.cstage.part`),
//! cancelamento cooperativo e telemetria de progresso.
//!
//! Só biblioteca padrão do Rust, compatível com Rust 1.75+ e Windows 10/11.

pub mod cache;
pub mod cloud_http;
pub mod config;
pub mod history;
pub mod index;
pub mod manifest;
pub mod perf_log;
pub mod runner;
pub mod saves;
pub mod scanner;
pub mod verify;

pub use cache::{
    apply_after_close, confirm_handoff, enforce_policy, free_space_bytes, game_exceeds_cache_cap,
    list_orphans, list_unregistered_cache_folders, load_cache_state,
    mark_interrupted_uploads_local_only, plan_eviction, preload_game, remove_game,
    remove_temporary, save_cache_state, stage_in, unix_now, upload_new_game,
    upload_new_game_http, upload_new_game_with_retry, validate_folder_name, CacheEntry,
    CacheEntryState, CacheError, CacheState, EnforceReport, RemoveReport, StageReport,
    UploadReport,
};
pub use cloud_http::{
    discover_teledisco_webdav, map_library_path_to_webdav, parse_rclone_cmdline, plan_send_game,
    redact_token, send_game, sync_tree_http, validate_local_webdav_url, CloudHttpClient,
    FilePlanKind, HttpSyncReport, PlannedFile, RemoteEntry, SendFailure, SendOptions, SendPlan,
    SendProgress, SendReport, WebDavCreds,
};
pub use config::{
    load_config, normalize_cache_root, save_config, validate_config, CachePolicy, Config,
    ConfigError,
};
pub use history::{
    drive_label, estimate, estimate_text, format_mb_per_s, format_range, format_span, history_path,
    iso8601_utc, last_copy_text, load_history, median, recent_of_kind, record_copy, save_history,
    settings_text, summary as history_summary, CopyEstimate, CopyKind, CopyRecord, HistoryEntry,
    HistorySummary, TransferHistory, ESTIMATE_SAMPLES, ESTIMATE_SPREAD, HISTORY_FILE, HISTORY_LIMIT,
    MIN_RECORD_BYTES, NO_ESTIMATE_TEXT,
};
pub use index::{load_index, save_index, set_exe_override, Game, Index, IndexError};
pub use manifest::{
    changed_files, load_manifest, manifest_path, save_manifest, snapshot_folder,
    sync_game_folder, write_manifest, FolderSyncEvent, FolderSyncOutcome, GameManifest,
    ManifestEntry, MANIFEST_DIR, MANIFEST_VERSION,
};
pub use perf_log::{log_path as perf_log_path, log_phase_ms, log_verify_counts, PhaseAccum, PhaseTimer, LOG_FILE};
pub use runner::{
    is_exe_running, play, play_local_only, play_with_events, play_with_events_http,
    recover_cache_entries, recover_cache_entries_http, PlayPhase, PlayReport, RecoveryReport,
    RunnerError, StageCopyStats,
};
pub use saves::{
    add_user_save_path, cloud_saves_root, discover_save_candidates,
    discover_save_candidates_in_roots, find_auto_save_dirs, is_noise_dir_name,
    remove_user_save_path, restore_user_saves, sync_all_saves, sync_auto_saves, sync_newer,
    sync_newer_selected, sync_user_saves, user_save_label, validate_user_save_path,
    DiscoveryResult, SaveCandidate, SaveError, SyncReport, SAVE_DISCOVERY_MAX_GROUPS,
    SAVE_DISCOVERY_NOISE_DIRS, SAVE_DISCOVERY_TIMEOUT,
};
pub use scanner::{
    check_stability_with, clean_title, is_ignored_folder_name, make_unique_id,
    measure_game_folder, scan_library, scan_library_with_progress, scan_single_game,
    upsert_scanned_game, FolderSnapshot, ScanError, ScanReport, SingleGameScan,
};
pub use verify::{
    delete_verified_copy, validate_delete_folder, verify_game, verify_game_files, DeleteCopyReport,
    DeleteKeptItem, VerifyFileResult, VerifyProgress, VerifyReport, VerifyStatus,
    VERIFY_BLOCK_SIZE, VERIFY_PARALLEL_FILES,
};

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Número padrão de threads de cópia.
pub const DEFAULT_THREADS: usize = 8;
/// Tamanho padrão do buffer por thread (4 MiB).
pub const DEFAULT_BUFFER_SIZE: usize = 4 * 1024 * 1024;
/// Limite mínimo de threads.
pub const MIN_THREADS: usize = 1;
/// Limite máximo de threads.
pub const MAX_THREADS: usize = 16;
/// Tolerância padrão de mtime na verificação incremental (2 segundos).
pub const DEFAULT_MTIME_TOLERANCE_SECS: u64 = 2;

const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
const EMA_ALPHA: f64 = 0.25;
const PART_SUFFIX: &str = ".cstage.part";

/// Opções de configuração da cópia.
#[derive(Debug, Clone)]
pub struct Options {
    /// Número de threads (limitado entre 1 e 16, nunca mais que o número de arquivos).
    pub threads: usize,
    /// Tamanho do buffer de leitura/escrita por thread, em bytes.
    pub buffer_size: usize,
    /// Tolerância de mtime (em segundos) para considerar um arquivo já copiado.
    pub mtime_tolerance_secs: u64,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            threads: DEFAULT_THREADS,
            buffer_size: DEFAULT_BUFFER_SIZE,
            mtime_tolerance_secs: DEFAULT_MTIME_TOLERANCE_SECS,
        }
    }
}

/// Ponto de telemetria entregue ao callback de progresso.
#[derive(Debug, Clone)]
pub struct Progress {
    /// Percentual concluído (0..=100).
    pub percent: f64,
    /// Bytes já copiados.
    pub bytes_done: u64,
    /// Total de bytes a copiar (soma dos arquivos que não serão pulados).
    pub bytes_total: u64,
    /// Velocidade suavizada (média móvel exponencial), em MB/s.
    pub mb_per_s: f64,
    /// Estimativa de tempo restante em segundos (None quando a velocidade é ~0).
    pub eta_secs: Option<f64>,
    /// Arquivo sendo copiado no momento (None antes do primeiro).
    pub current_file: Option<String>,
    /// Quantidade de arquivos já concluídos nesta cópia.
    pub files_done: u64,
    /// Quantidade total de arquivos a copiar nesta cópia.
    pub files_total: u64,
    /// Arquivos atualmente em leitura pelas threads de cópia.
    pub active_files: Vec<String>,
}

/// Falha de um único arquivo durante a cópia.
#[derive(Debug, Clone)]
pub struct FileFailure {
    /// Caminho relativo à origem.
    pub path: PathBuf,
    /// Mensagem de erro.
    pub message: String,
}

/// Resultado final de uma operação de cópia.
#[derive(Debug)]
pub struct Report {
    pub copied_files: u64,
    pub copied_bytes: u64,
    pub skipped_files: u64,
    pub skipped_bytes: u64,
    pub failed: Vec<FileFailure>,
    pub cancelled: bool,
    pub elapsed: Duration,
    /// Segundos até o primeiro byte gravado (espera inicial).
    pub first_byte_secs: f64,
    /// Segundos de cópia depois do primeiro byte gravado.
    pub copy_secs: f64,
}

struct FileJob {
    rel: PathBuf,
    src: PathBuf,
    dst: PathBuf,
    size: u64,
}

struct SharedState {
    queue: Mutex<VecDeque<FileJob>>,
    bytes_done: AtomicU64,
    copied_files: AtomicU64,
    copied_bytes: AtomicU64,
    active_workers: AtomicUsize,
    failures: Mutex<Vec<FileFailure>>,
    current_file: Mutex<Option<String>>,
    files_total: u64,
    active_files: Mutex<Vec<Option<String>>>,
    /// Nanossegundos desde o início da cópia até o primeiro byte gravado (+1; 0 = ainda não).
    first_byte_nanos: AtomicU64,
}
/// Copia recursivamente a árvore em `src` para `dst`.
///
/// `cancel` permite interromper a cópia cooperativamente (checada a cada bloco).
/// `on_progress` é chamado a cada 250 ms e uma última vez ao terminar.
pub fn copy_tree(
    src: &Path,
    dst: &Path,
    opts: &Options,
    cancel: Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(&Progress),
) -> io::Result<Report> {
    let threads = opts.threads.clamp(MIN_THREADS, MAX_THREADS);
    let buffer_size = if opts.buffer_size == 0 {
        DEFAULT_BUFFER_SIZE
    } else {
        opts.buffer_size
    };
    let tolerance = opts.mtime_tolerance_secs;
    let start = Instant::now();

    if !src.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("origem não existe ou não é diretório: {}", src.display()),
        ));
    }
    fs::create_dir_all(dst)?;

    let mut jobs = Vec::new();
    let mut skipped_files = 0u64;
    let mut skipped_bytes = 0u64;
    walk(
        src,
        src,
        dst,
        tolerance,
        &mut jobs,
        &mut skipped_files,
        &mut skipped_bytes,
    )?;

    // Maiores arquivos primeiro: evita que threads fiquem ociosas no fim.
    jobs.sort_by(|a, b| b.size.cmp(&a.size));

    let total_bytes: u64 = jobs.iter().map(|j| j.size).sum();
    let total_files = jobs.len() as u64;
    let n_threads = threads.min(jobs.len());

    let state = Arc::new(SharedState {
        queue: Mutex::new(jobs.into_iter().collect()),
        bytes_done: AtomicU64::new(0),
        copied_files: AtomicU64::new(0),
        copied_bytes: AtomicU64::new(0),
        active_workers: AtomicUsize::new(n_threads),
        failures: Mutex::new(Vec::new()),
        current_file: Mutex::new(None),
        files_total: total_files,
        active_files: Mutex::new(vec![None; n_threads]),
        first_byte_nanos: AtomicU64::new(0),
    });

    let mut handles = Vec::with_capacity(n_threads);
    for worker_id in 0..n_threads {
        let state = Arc::clone(&state);
        let cancel = Arc::clone(&cancel);
        handles.push(std::thread::spawn(move || {
            worker(worker_id, state, cancel, buffer_size, start)
        }));
    }

    // Laço de telemetria, executado na thread chamadora (única dona do callback).
    let mut last_time = start;
    let mut last_bytes = 0u64;
    let mut ema = 0.0f64;
    let mut first_sample = true;
    loop {
        let active = state.active_workers.load(Ordering::SeqCst);
        let done = state.bytes_done.load(Ordering::SeqCst);
        let now = Instant::now();
        if now.duration_since(last_time) >= PROGRESS_INTERVAL {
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
                ema = EMA_ALPHA * inst_mb + (1.0 - EMA_ALPHA) * ema;
            }
            let p = build_progress(total_bytes, done, ema, state.as_ref());
            on_progress(&p);
            last_time = now;
            last_bytes = done;
        }
        if active == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    for h in handles {
        let _ = h.join();
    }

    // Último progresso ao terminar.
    let done = state.bytes_done.load(Ordering::SeqCst);
    let p = build_progress(total_bytes, done, ema, state.as_ref());
    on_progress(&p);

    let failed = (*state.failures.lock().unwrap()).clone();

    // Espera inicial = tempo até o primeiro byte gravado; cópia = o resto.
    let elapsed = start.elapsed();
    let first_byte_nanos = state.first_byte_nanos.load(Ordering::SeqCst);
    let copied_bytes_total = state.copied_bytes.load(Ordering::SeqCst);
    let (first_byte_secs, copy_secs) = if first_byte_nanos > 0 && copied_bytes_total > 0 {
        let wait = ((first_byte_nanos - 1) as f64 / 1_000_000_000.0).min(elapsed.as_secs_f64());
        (wait, (elapsed.as_secs_f64() - wait).max(0.0))
    } else {
        (elapsed.as_secs_f64(), 0.0)
    };

    Ok(Report {
        copied_files: state.copied_files.load(Ordering::SeqCst),
        copied_bytes: copied_bytes_total,
        skipped_files,
        skipped_bytes,
        failed,
        cancelled: cancel.load(Ordering::SeqCst),
        elapsed,
        first_byte_secs,
        copy_secs,
    })
}
fn build_progress(total: u64, done: u64, ema_mb: f64, state: &SharedState) -> Progress {
    let percent = if total == 0 {
        100.0
    } else {
        (done as f64 / total as f64) * 100.0
    };
    let remaining = total.saturating_sub(done);
    let eta_secs = if ema_mb > 0.0 {
        Some(remaining as f64 / (ema_mb * 1024.0 * 1024.0))
    } else {
        None
    };
    let active_files: Vec<String> = state
        .active_files
        .lock()
        .unwrap()
        .iter()
        .filter_map(|opt| opt.clone())
        .collect();
    Progress {
        percent,
        bytes_done: done,
        bytes_total: total,
        mb_per_s: ema_mb,
        eta_secs,
        current_file: (*state.current_file.lock().unwrap()).clone(),
        files_done: state.copied_files.load(Ordering::SeqCst),
        files_total: state.files_total,
        active_files,
    }
}

fn worker(
    worker_id: usize,
    state: Arc<SharedState>,
    cancel: Arc<AtomicBool>,
    buffer_size: usize,
    start: Instant,
) {
    let mut buffer = vec![0u8; buffer_size];
    loop {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        let job = {
            let mut q = state.queue.lock().unwrap();
            q.pop_front()
        };
        let job = match job {
            Some(j) => j,
            None => break,
        };
        let rel_str = job.rel.to_string_lossy().into_owned();
        {
            let mut cur = state.current_file.lock().unwrap();
            *cur = Some(rel_str.clone());
        }
        {
            let mut active = state.active_files.lock().unwrap();
            if let Some(slot) = active.get_mut(worker_id) {
                *slot = Some(rel_str);
            }
        }
        let part = part_path_for(&job.dst);
        let res = copy_one(
            &job.src,
            &job.dst,
            &part,
            job.size,
            &mut buffer,
            &cancel,
            &state.first_byte_nanos,
            &start,
        );
        {
            let mut active = state.active_files.lock().unwrap();
            if let Some(slot) = active.get_mut(worker_id) {
                *slot = None;
            }
        }
        match res {
            Ok(bytes) => {
                state.bytes_done.fetch_add(bytes, Ordering::SeqCst);
                state.copied_files.fetch_add(1, Ordering::SeqCst);
                state.copied_bytes.fetch_add(bytes, Ordering::SeqCst);
            }
            Err(e) => {
                let _ = fs::remove_file(&part);
                state.failures.lock().unwrap().push(FileFailure {
                    path: job.rel.clone(),
                    message: e.to_string(),
                });
                if cancel.load(Ordering::SeqCst) {
                    break;
                }
            }
        }
    }
    state.active_workers.fetch_sub(1, Ordering::SeqCst);
}

/// Caminho do arquivo temporário: `<destino>.cstage.part`.
fn part_path_for(final_path: &Path) -> PathBuf {
    let mut s = final_path.as_os_str().to_owned();
    s.push(PART_SUFFIX);
    PathBuf::from(s)
}

fn copy_one(
    src: &Path,
    dst: &Path,
    part: &Path,
    expected_size: u64,
    buffer: &mut [u8],
    cancel: &AtomicBool,
    first_byte_nanos: &AtomicU64,
    start: &Instant,
) -> io::Result<u64> {
    let mut infile = File::open(src)?;
    let meta = infile.metadata()?;
    if meta.len() != expected_size {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!(
                "tamanho da origem mudou antes da cópia (esperado {}, encontrado {})",
                expected_size,
                meta.len()
            ),
        ));
    }

    let mut outfile = File::create(part)?;
    let result = (|| -> io::Result<u64> {
        outfile.set_len(expected_size)?;
        let mut written: u64 = 0;
        loop {
            if cancel.load(Ordering::SeqCst) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cópia cancelada"));
            }
            let n = infile.read(buffer)?;
            if n == 0 {
                break;
            }
            outfile.write_all(&buffer[..n])?;
            if written == 0 {
                // Primeiro byte gravado: marca o fim da espera inicial.
                let now_nanos = (start.elapsed().as_nanos() as u64).saturating_add(1);
                let _ = first_byte_nanos.compare_exchange(
                    0,
                    now_nanos,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
            }
            written += n as u64;
        }
        if written != expected_size {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!(
                    "tamanho da origem mudou durante a cópia (esperado {}, copiados {})",
                    expected_size, written
                ),
            ));
        }
        outfile.flush()?;
        let mtime = meta.modified()?;
        outfile.set_modified(mtime)?;
        Ok(written)
    })();
    drop(outfile);

    match result {
        Ok(written) => {
            // No Windows, `std::fs::rename` substitui um destino já existente
            // (MoveFileExW com MOVEFILE_REPLACE_EXISTING), então basta renomear.
            fs::rename(part, dst)?;
            Ok(written)
        }
        Err(e) => {
            let _ = fs::remove_file(part);
            Err(e)
        }
    }
}
fn walk(
    src_root: &Path,
    src_dir: &Path,
    dst_root: &Path,
    tolerance: u64,
    jobs: &mut Vec<FileJob>,
    skipped_files: &mut u64,
    skipped_bytes: &mut u64,
) -> io::Result<()> {
    for entry in fs::read_dir(src_dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue, // arquivo sumiu durante o scan: ignora
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            let rel = match path.strip_prefix(src_root) {
                Ok(r) => r,
                Err(_) => continue,
            };
            let dst_sub = dst_root.join(rel);
            fs::create_dir_all(&dst_sub)?;
            walk(
                src_root,
                &path,
                dst_root,
                tolerance,
                jobs,
                skipped_files,
                skipped_bytes,
            )?;
        } else if meta.is_file() {
            let rel = match path.strip_prefix(src_root) {
                Ok(r) => r.to_path_buf(),
                Err(_) => continue,
            };
            let dst_file = dst_root.join(&rel);
            if should_skip(&dst_file, &meta, tolerance) {
                *skipped_files += 1;
                *skipped_bytes += meta.len();
            } else {
                jobs.push(FileJob {
                    rel,
                    src: path,
                    dst: dst_file,
                    size: meta.len(),
                });
            }
        }
    }
    Ok(())
}

fn should_skip(dst: &Path, src_meta: &fs::Metadata, tolerance: u64) -> bool {
    let dst_meta = match fs::metadata(dst) {
        Ok(m) => m,
        Err(_) => return false,
    };
    if !dst_meta.is_file() {
        return false;
    }
    if dst_meta.len() != src_meta.len() {
        return false;
    }
    let sm = match src_meta.modified() {
        Ok(t) => t,
        Err(_) => return false,
    };
    let dm = match dst_meta.modified() {
        Ok(t) => t,
        Err(_) => return false,
    };
    let diff = match sm.duration_since(dm) {
        Ok(d) => d,
        Err(e) => e.duration(),
    };
    diff.as_secs() <= tolerance
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let mut p = std::env::temp_dir();
        p.push(format!("cloudstage_test_{}_{}_{}", tag, std::process::id(), n));
        let _ = fs::remove_dir_all(&p);
        p
    }

    fn build_tree(root: &Path) {
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(root.join("emptydir")).unwrap();
        let large = vec![b'A'; 8 * 1024 * 1024];
        let medium = vec![b'B'; 1024 * 1024];
        fs::write(root.join("large.bin"), &large).unwrap();
        fs::write(root.join("medium.bin"), &medium).unwrap();
        fs::write(root.join("small.txt"), b"small file content").unwrap();
        fs::write(root.join("empty.bin"), b"").unwrap();
        fs::write(root.join("sub").join("nested.txt"), b"nested content").unwrap();
    }

    fn list_files(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap() {
                let e = e.unwrap();
                let p = e.path();
                let ft = e.file_type().unwrap();
                if ft.is_symlink() {
                    continue;
                }
                if ft.is_dir() {
                    stack.push(p);
                } else if ft.is_file() {
                    out.push(p.strip_prefix(dir).unwrap().to_path_buf());
                }
            }
        }
        out
    }

    fn total_tree_bytes(dir: &Path) -> u64 {
        list_files(dir)
            .iter()
            .map(|rel| fs::metadata(dir.join(rel)).unwrap().len())
            .sum()
    }

    fn assert_trees_equal(src: &Path, dst: &Path) {
        let src_files = list_files(src);
        let dst_files = list_files(dst);
        assert_eq!(src_files.len(), dst_files.len(), "número de arquivos difere");
        for rel in &src_files {
            let d = dst.join(rel);
            assert!(d.is_file(), "falta arquivo no destino: {}", rel.display());
            assert_eq!(
                fs::read(src.join(rel)).unwrap(),
                fs::read(&d).unwrap(),
                "conteúdo difere em {}",
                rel.display()
            );
        }
    }

    fn assert_no_part(dir: &Path) {
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap() {
                let e = e.unwrap();
                let p = e.path();
                if e.file_type().unwrap().is_dir() {
                    stack.push(p);
                } else {
                    assert!(
                        !p.to_string_lossy().ends_with(PART_SUFFIX),
                        "sobrou arquivo temporário: {}",
                        p.display()
                    );
                }
            }
        }
    }

    fn run(src: &Path, dst: &Path, opts: &Options) -> Report {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut cb = |_p: &Progress| {};
        copy_tree(src, dst, opts, cancel, &mut cb).unwrap()
    }

    #[test]
    fn copies_tree_and_keeps_no_part() {
        let base = temp_dir("tree");
        let src = base.join("src");
        let dst = base.join("dst");
        build_tree(&src);
        let report = run(&src, &dst, &Options::default());
        assert_eq!(report.copied_files, 5);
        assert_eq!(report.copied_bytes, total_tree_bytes(&src));
        assert_eq!(report.skipped_files, 0);
        assert_eq!(report.skipped_bytes, 0);
        assert!(report.failed.is_empty());
        assert!(!report.cancelled);
        assert!(dst.join("emptydir").is_dir());
        assert_trees_equal(&src, &dst);
        assert_no_part(&dst);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn second_copy_skips_everything() {
        let base = temp_dir("skip");
        let src = base.join("src");
        let dst = base.join("dst");
        build_tree(&src);
        run(&src, &dst, &Options::default());
        let report = run(&src, &dst, &Options::default());
        assert_eq!(report.copied_files, 0);
        assert_eq!(report.copied_bytes, 0);
        assert_eq!(report.skipped_files, 5);
        assert_eq!(report.skipped_bytes, total_tree_bytes(&src));
        assert!(report.failed.is_empty());
        assert!(!report.cancelled);
        assert_no_part(&dst);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn changed_file_is_recopied() {
        let base = temp_dir("changed");
        let src = base.join("src");
        let dst = base.join("dst");
        build_tree(&src);
        run(&src, &dst, &Options::default());
        // Altera conteúdo (e tamanho) de um arquivo.
        fs::write(src.join("small.txt"), b"small file content CHANGED with more bytes").unwrap();
        let report = run(&src, &dst, &Options::default());
        assert_eq!(report.copied_files, 1);
        assert_eq!(report.skipped_files, 4);
        assert!(report.failed.is_empty());
        assert_eq!(
            fs::read(dst.join("small.txt")).unwrap(),
            b"small file content CHANGED with more bytes"
        );
        assert_no_part(&dst);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn cancel_mid_copy_leaves_no_partial() {
        let base = temp_dir("cancel");
        let src = base.join("src");
        let dst = base.join("dst");
        fs::create_dir_all(&src).unwrap();
        let large = vec![b'Z'; 64 * 1024 * 1024];
        fs::write(src.join("big.bin"), &large).unwrap();
        fs::write(src.join("small.txt"), b"hello").unwrap();

        let opts = Options {
            threads: 1,
            buffer_size: 4096,
            mtime_tolerance_secs: 2,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let c2 = Arc::clone(&cancel);
        let probe = dst.join("big.bin.cstage.part");

        // Observa o arquivo temporário aparecer e, então, cancela a cópia.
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
        let report = copy_tree(&src, &dst, &opts, cancel, &mut cb).unwrap();
        watcher.join().unwrap();

        assert!(report.cancelled);
        assert!(!dst.join("big.bin").exists(), "arquivo final não deveria existir após cancelar");
        assert_no_part(&dst);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn progress_reports_files_done_and_total() {
        let base = temp_dir("prog_files");
        let src = base.join("src");
        let dst = base.join("dst");
        build_tree(&src);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut last: Option<Progress> = None;
        let mut cb = |p: &Progress| {
            last = Some(p.clone());
        };
        copy_tree(&src, &dst, &Options::default(), cancel, &mut cb).unwrap();
        let last = last.unwrap();
        assert_eq!(last.files_total, 5);
        assert_eq!(last.files_done, 5);
        assert!(last.active_files.is_empty());
        fs::remove_dir_all(&base).unwrap();
    }
}





