//! Executa o jogo do cache em um Job Object e conta o tempo jogado (Windows).

use crate::cache::{
    apply_after_close, enforce_policy, load_cache_state, remove_temporary, save_cache_state,
    unix_now,
};
use crate::cloud_http::CloudHttpClient;
use crate::config::{CachePolicy, Config};
use crate::index::Index;
use crate::manifest::{sync_game_folder, sync_game_folder_http, write_manifest, FolderSyncEvent};
use crate::perf_log::{PhaseAccum, PhaseTimer};
use crate::saves::{find_auto_save_dirs, restore_user_saves, sync_all_saves, sync_all_saves_http};
use crate::{stage_in, Progress};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// Erros de execução do jogo.
#[derive(Debug)]
pub enum RunnerError {
    Io(io::Error),
    Cache(String),
    GameNotFound(String),
    NoExe(String),
    ExeMissing(String),
    Spawn(String),
    Cancelled,
}

impl fmt::Display for RunnerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RunnerError::Io(e) => write!(f, "erro de I/O ao executar: {}", e),
            RunnerError::Cache(m) => write!(f, "{}", m),
            RunnerError::GameNotFound(m) => write!(f, "{}", m),
            RunnerError::NoExe(m) => write!(f, "{}", m),
            RunnerError::ExeMissing(m) => write!(f, "{}", m),
            RunnerError::Spawn(m) => write!(f, "{}", m),
            RunnerError::Cancelled => write!(f, "execução cancelada"),
        }
    }
}

impl std::error::Error for RunnerError {}

impl From<io::Error> for RunnerError {
    fn from(e: io::Error) -> Self {
        RunnerError::Io(e)
    }
}

impl From<crate::cache::CacheError> for RunnerError {
    fn from(e: crate::cache::CacheError) -> Self {
        RunnerError::Cache(e.to_string())
    }
}

/// Fases da execução do jogo notificadas ao chamador.
#[derive(Debug, Clone)]
pub enum PlayPhase {
    Staging,
    Running,
    SyncingSaves { files_done: u64, files_total: u64 },
    /// Começou o envio das alterações da pasta do jogo para a nuvem.
    SyncingGame { files_total: u64, bytes_total: u64 },
    /// Terminou o envio das alterações da pasta do jogo.
    GameSynced { files_done: u64 },
}

/// Só limpa o cache depois que o envio da pasta e dos saves deu certo.
fn should_cleanup_after_close(saves_ok: bool, folder_ok: bool) -> bool {
    saves_ok && folder_ok
}

/// Resultado da recuperação de sessões pendentes ao abrir o launcher.
#[derive(Debug, Default, Clone)]
pub struct RecoveryReport {
    pub still_running: Vec<String>,
    pub synced_games: Vec<(String, String)>,
    pub errors: Vec<String>,
}

/// Dados da cópia do stage feita ao abrir um jogo (para o histórico e a UI).
#[derive(Debug, Clone, Copy, Default)]
pub struct StageCopyStats {
    /// Bytes realmente copiados (sem os pulados).
    pub bytes: u64,
    /// Segundos até o primeiro byte gravado (espera inicial).
    pub wait_secs: f64,
    /// Segundos de cópia depois do primeiro byte gravado.
    pub copy_secs: f64,
    pub cancelled: bool,
    pub failed: bool,
}

/// Resultado de uma execução.
#[derive(Debug)]
pub struct PlayReport {
    pub id: String,
    pub playtime_secs: u64,
    pub exit_code: Option<u32>,
    pub still_active: bool,
    pub cancelled: bool,
    pub saves_synced: bool,
    pub save_conflicts: Vec<String>,
    pub save_errors: Vec<String>,
    /// Arquivos da pasta do jogo enviados ao fechar (só o que mudou desde o manifesto).
    pub game_files_sent: u64,
    /// Bytes desses arquivos.
    pub game_bytes_sent: u64,
    /// Arquivos que não foram sobrescritos porque a nuvem estava mais nova.
    pub game_conflicts: Vec<String>,
    /// Erros do envio das alterações da pasta do jogo.
    pub game_errors: Vec<String>,
    /// `true` quando o envio da pasta do jogo terminou sem erros (ou nada mudou).
    pub folder_synced: bool,
    /// `true` quando a cópia temporária foi apagada do SSD depois do envio dar certo.
    pub temporary_removed: bool,
    /// Tempos da cópia do stage (zerado em `play_local_only`).
    pub stage_copy: StageCopyStats,
}

/// Guard que garante `in_use = false` e o registro do tempo, mesmo em erro/panic.
struct PlayGuard {
    cache_root: PathBuf,
    id: String,
}

impl Drop for PlayGuard {
    fn drop(&mut self) {
        if let Ok(mut state) = load_cache_state(&self.cache_root) {
            if let Some(e) = state.entries.iter_mut().find(|e| e.id == self.id) {
                e.in_use = false;
                e.last_used = unix_now();
            }
            let _ = save_cache_state(&self.cache_root, &state);
        }
    }
}
/// Copia (se preciso) e executa o jogo, esperando todos os descendentes sarem.
pub fn play(
    config: &Config,
    index: &mut Index,
    id: &str,
    cancel: Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(&Progress),
) -> Result<PlayReport, RunnerError> {
    play_with_events(config, index, id, cancel, on_progress, &mut |_| {})
}

/// Igual a `play`, mas notifica mudanças de fase (`Staging`, `Running`, `SyncingSaves`).
pub fn play_with_events(
    config: &Config,
    index: &mut Index,
    id: &str,
    cancel: Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(&Progress),
    on_phase: &mut dyn FnMut(PlayPhase),
) -> Result<PlayReport, RunnerError> {
    play_with_events_inner(config, index, id, None, cancel, on_progress, on_phase)
}

/// Igual a `play_with_events`, mas envia alterações e saves exclusivamente via `CloudHttpClient`.
pub fn play_with_events_http(
    client: &CloudHttpClient,
    config: &Config,
    index: &mut Index,
    id: &str,
    cancel: Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(&Progress),
    on_phase: &mut dyn FnMut(PlayPhase),
) -> Result<PlayReport, RunnerError> {
    play_with_events_inner(config, index, id, Some(client), cancel, on_progress, on_phase)
}

fn play_with_events_inner(
    config: &Config,
    index: &mut Index,
    id: &str,
    http_client: Option<&CloudHttpClient>,
    cancel: Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(&Progress),
    on_phase: &mut dyn FnMut(PlayPhase),
) -> Result<PlayReport, RunnerError> {
    let cache_root = Path::new(&config.cache_root);
    // Tempos das gravações de estado somados numa única linha "gravacao_estado".
    let mut state_log = PhaseAccum::start(cache_root, id, "gravacao_estado");
    on_phase(PlayPhase::Staging);

    // 1. Saves pendentes de uma sessão anterior: sincroniza antes de copiar.
    let scan_phase = PhaseTimer::start(cache_root, id, "varredura");
    {
        let state = load_cache_state(cache_root)?;
        if state.entries.iter().any(|e| e.id == id && e.pending_saves) {
            let r = match http_client {
                Some(c) => sync_all_saves_http(c, config, index, id, &cancel),
                None => sync_all_saves(config, index, id, &cancel),
            };
            if r.has_errors() {
                return Err(RunnerError::Cache(
                    "saves pendentes não puderam ser sincronizados; recusando abrir o jogo"
                        .to_string(),
                ));
            }
            let mut state = load_cache_state(cache_root)?;
            if let Some(e) = state.entries.iter_mut().find(|e| e.id == id) {
                e.pending_saves = false;
            }
            let t = Instant::now();
            save_cache_state(cache_root, &state)?;
            state_log.add(t.elapsed());
        }
    }
    drop(scan_phase);

    // 2. stage in (copia se faltar; as fases dele são registradas no próprio stage_in).
    let stage = stage_in(config, index, id, Arc::clone(&cancel), on_progress)?;
    if !stage.ready {
        return Err(RunnerError::Cache(
            "stage in não completou; não vou executar".to_string(),
        ));
    }
    let stage_copy = StageCopyStats {
        bytes: stage.report.copied_bytes,
        wait_secs: stage.report.first_byte_secs,
        copy_secs: stage.report.copy_secs,
        cancelled: stage.report.cancelled,
        failed: !stage.report.failed.is_empty(),
    };

    // 3. Restaura saves do usuário (nuvem -> externo), melhor esforço.
    {
        let game = index
            .games
            .iter()
            .find(|g| g.id == id)
            .ok_or_else(|| RunnerError::GameNotFound(format!("jogo '{}' não encontrado no índice", id)))?;
        let _ = restore_user_saves(config, &game.folder, &game.save_paths, &cancel);
    }

    // 4. Escolhe o exe (override ou auto) e confere que existe no cache.
    let (folder, exe_rel) = {
        let game = index
            .games
            .iter()
            .find(|g| g.id == id)
            .ok_or_else(|| RunnerError::GameNotFound(format!("jogo '{}' não encontrado no índice", id)))?;
        let exe_rel = game
            .exe_override
            .clone()
            .or_else(|| game.exe_auto.clone())
            .ok_or_else(|| RunnerError::NoExe(format!("jogo '{}' sem executável; use set-exe", id)))?;
        (game.folder.clone(), exe_rel)
    };
    let exe_path = cache_root.join(&folder).join(&exe_rel);
    if !exe_path.is_file() {
        return Err(RunnerError::ExeMissing(format!(
            "executável '{}' não existe no cache; rode o stage de novo",
            exe_path.display()
        )));
    }

    // 5. Marca in_use = true e pending_saves = true antes de abrir.
    let mut state = load_cache_state(cache_root)?;
    {
        let entry = state
            .entries
            .iter_mut()
            .find(|e| e.id == id)
            .ok_or_else(|| RunnerError::Cache(format!("jogo '{}' não está no registro do cache", id)))?;
        entry.in_use = true;
        entry.pending_saves = true;
        entry.last_used = unix_now();
    }
    let t = Instant::now();
    save_cache_state(cache_root, &state)?;
    state_log.add(t.elapsed());

    // 6. Executa (guard limpa in_use sempre) e depois sincroniza + limpa.
    #[cfg(windows)]
    {
        let guard = PlayGuard {
            cache_root: cache_root.to_path_buf(),
            id: id.to_string(),
        };
        on_phase(PlayPhase::Running);
        let (playtime, exit_code, still_active, cancelled) = run_process(&exe_path, &cancel)?;

        // O jogo fechou: limpa in_use antes de sincronizar/limpar (o guard cuida de erros).
        {
            let mut state = load_cache_state(cache_root)?;
            if let Some(e) = state.entries.iter_mut().find(|e| e.id == id) {
                e.in_use = false;
            }
            let t = Instant::now();
            save_cache_state(cache_root, &state)?;
            state_log.add(t.elapsed());
        }

        if let Some(g) = index.games.iter_mut().find(|g| g.id == id) {
            g.playtime_secs = g.playtime_secs.saturating_add(playtime);
        }

        // 5.1 Pasta do jogo: compara com o manifesto e envia só os arquivos novos/alterados.
        let folder_sync_phase = PhaseTimer::start(cache_root, id, "copia");
        let folder_sync = {
            let mut on_folder_event = |ev: FolderSyncEvent| match ev {
                FolderSyncEvent::Started { files, bytes } => on_phase(PlayPhase::SyncingGame {
                    files_total: files,
                    bytes_total: bytes,
                }),
                FolderSyncEvent::Finished { files_done } => {
                    on_phase(PlayPhase::GameSynced { files_done })
                }
            };
            match http_client {
                Some(c) => {
                    sync_game_folder_http(c, config, id, &folder, &cancel, &mut on_folder_event)
                }
                None => sync_game_folder(config, id, &folder, &cancel, &mut on_folder_event),
            }
        };
        drop(folder_sync_phase);
        let mut game_errors = folder_sync.errors.clone();
        let mut game_conflicts = Vec::new();
        let mut game_files_sent = 0u64;
        let mut game_bytes_sent = 0u64;
        if let Some(rep) = folder_sync.report.as_ref() {
            game_files_sent = rep.copied;
            game_bytes_sent = rep.bytes;
            game_conflicts = rep.conflicts.clone();
            game_errors.extend(rep.errors.clone());
        }
        let folder_synced = game_errors.is_empty();

        let save_total = count_save_sources(cache_root, index, id);
        on_phase(PlayPhase::SyncingSaves {
            files_done: 0,
            files_total: save_total,
        });
        let sync = match http_client {
            Some(c) => sync_all_saves_http(c, config, index, id, &cancel),
            None => sync_all_saves(config, index, id, &cancel),
        };
        on_phase(PlayPhase::SyncingSaves {
            files_done: save_total,
            files_total: save_total,
        });
        let mut saves_synced = false;
        let mut temporary_removed = false;
        if should_cleanup_after_close(!sync.has_errors(), folder_synced) {
            let mut state = load_cache_state(cache_root)?;
            let mut temporary = false;
            if let Some(e) = state.entries.iter_mut().find(|e| e.id == id) {
                e.pending_saves = false;
                temporary = e.temporary;
            }
            let t = Instant::now();
            save_cache_state(cache_root, &state)?;
            state_log.add(t.elapsed());
            saves_synced = true;
            // A limpeza do cache só roda depois do envio dar certo.
            let t = Instant::now();
            match &config.cache_policy {
                CachePolicy::None => {
                    let _ = apply_after_close(config, id);
                    temporary_removed = temporary && !cache_root.join(&folder).exists();
                }
                _ => {
                    if temporary {
                        temporary_removed = remove_temporary(config, id).unwrap_or(false);
                    } else {
                        let _ = enforce_policy(config, &[]);
                    }
                }
            }
            state_log.add(t.elapsed());
        }

        drop(guard);
        Ok(PlayReport {
            id: id.to_string(),
            playtime_secs: playtime,
            exit_code,
            still_active,
            cancelled,
            saves_synced,
            save_conflicts: sync.conflicts,
            save_errors: sync.errors,
            game_files_sent,
            game_bytes_sent,
            game_conflicts,
            game_errors,
            folder_synced,
            temporary_removed,
            stage_copy,
        })
    }
    #[cfg(not(windows))]
    {
        let _ = cancel;
        let _ = index;
        let _ = cache_root;
        Err(RunnerError::Spawn("play só funciona no Windows".to_string()))
    }
}

/// Executa um jogo já presente no SSD (`local_only` ou `uploading`) sem `stage_in`.
pub fn play_local_only(
    config: &Config,
    id: &str,
    folder: &str,
    exe_rel: &str,
    cancel: Arc<AtomicBool>,
    on_phase: &mut dyn FnMut(PlayPhase),
) -> Result<PlayReport, RunnerError> {
    let cache_root = Path::new(&config.cache_root);
    let exe_path = cache_root.join(folder).join(exe_rel);
    if !exe_path.is_file() {
        return Err(RunnerError::ExeMissing(format!(
            "executável '{}' não existe no cache",
            exe_path.display()
        )));
    }

    let mut state_log = PhaseAccum::start(cache_root, id, "gravacao_estado");
    let scan_phase = PhaseTimer::start(cache_root, id, "varredura");
    let mut state = load_cache_state(cache_root)?;
    if let Some(entry) = state.entries.iter_mut().find(|e| e.id == id || e.folder == folder) {
        entry.in_use = true;
        entry.pending_saves = true;
        entry.last_used = unix_now();
    }
    let t = Instant::now();
    save_cache_state(cache_root, &state)?;
    state_log.add(t.elapsed());
    // Manifesto da pasta no cache: base para enviar só o que mudar ao fechar.
    let _ = write_manifest(cache_root, id, &cache_root.join(folder));
    drop(scan_phase);

    #[cfg(windows)]
    {
        let guard = PlayGuard {
            cache_root: cache_root.to_path_buf(),
            id: id.to_string(),
        };
        on_phase(PlayPhase::Running);
        let (playtime, exit_code, still_active, cancelled) = run_process(&exe_path, &cancel)?;

        // O jogo fechou: limpa in_use antes de sincronizar.
        {
            let mut state = load_cache_state(cache_root)?;
            if let Some(e) = state.entries.iter_mut().find(|e| e.id == id || e.folder == folder) {
                e.in_use = false;
                e.last_used = unix_now();
            }
            let t = Instant::now();
            save_cache_state(cache_root, &state)?;
            state_log.add(t.elapsed());
        }

        // Só envia alterações quando a pasta já existe na nuvem; jogo novo é enviado
        // pelo fluxo de envio da pasta inteira.
        let in_cloud = Path::new(&config.library_root).join(folder).is_dir();
        let mut game_errors: Vec<String> = Vec::new();
        let mut game_conflicts: Vec<String> = Vec::new();
        let mut game_files_sent = 0u64;
        let mut game_bytes_sent = 0u64;
        if in_cloud {
            let folder_sync_phase = PhaseTimer::start(cache_root, id, "copia");
            let folder_sync = {
                let mut on_folder_event = |ev: FolderSyncEvent| match ev {
                    FolderSyncEvent::Started { files, bytes } => on_phase(
                        PlayPhase::SyncingGame {
                            files_total: files,
                            bytes_total: bytes,
                        },
                    ),
                    FolderSyncEvent::Finished { files_done } => {
                        on_phase(PlayPhase::GameSynced { files_done })
                    }
                };
                sync_game_folder(config, id, folder, &cancel, &mut on_folder_event)
            };
            drop(folder_sync_phase);
            game_errors.extend(folder_sync.errors.clone());
            if let Some(rep) = folder_sync.report.as_ref() {
                game_files_sent = rep.copied;
                game_bytes_sent = rep.bytes;
                game_conflicts = rep.conflicts.clone();
                game_errors.extend(rep.errors.clone());
            }
        }
        let folder_synced = game_errors.is_empty();
        let mut temporary_removed = false;
        if folder_synced && in_cloud {
            let mut state = load_cache_state(cache_root)?;
            let mut temporary = false;
            if let Some(e) = state.entries.iter_mut().find(|e| e.id == id || e.folder == folder) {
                e.pending_saves = false;
                temporary = e.temporary;
            }
            let t = Instant::now();
            save_cache_state(cache_root, &state)?;
            state_log.add(t.elapsed());
            if temporary {
                let t = Instant::now();
                temporary_removed = remove_temporary(config, id).unwrap_or(false);
                state_log.add(t.elapsed());
            }
        }

        drop(guard);
        Ok(PlayReport {
            id: id.to_string(),
            playtime_secs: playtime,
            exit_code,
            still_active,
            cancelled,
            saves_synced: false,
            save_conflicts: Vec::new(),
            save_errors: Vec::new(),
            game_files_sent,
            game_bytes_sent,
            game_conflicts,
            game_errors,
            folder_synced,
            temporary_removed,
            stage_copy: StageCopyStats::default(),
        })
    }
    #[cfg(not(windows))]
    {
        let _ = (cancel, on_phase);
        Err(RunnerError::Spawn("play só funciona no Windows".to_string()))
    }
}
#[cfg(windows)]
fn run_process(
    exe_path: &Path,
    cancel: &AtomicBool,
) -> Result<(u64, Option<u32>, bool, bool), RunnerError> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, QueryInformationJobObject,
        JobObjectBasicAccountingInformation, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    };
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, GetExitCodeProcess, ResumeThread, CREATE_SUSPENDED, PROCESS_INFORMATION,
        STARTUPINFOW,
    };

    let start = Instant::now();

    let exe_wide: Vec<u16> = exe_path.as_os_str().encode_wide().chain(Some(0)).collect();
    let cwd = exe_path.parent().unwrap_or(Path::new("."));
    let cwd_wide: Vec<u16> = cwd.as_os_str().encode_wide().chain(Some(0)).collect();

    // Job Object (sem KILL_ON_JOB_CLOSE: se o launcher cair, o jogo continua).
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job == 0 {
        return Err(RunnerError::Spawn("não consegui criar o Job Object".to_string()));
    }

    // Processo suspenso, para evitar corrida antes de entrar no job.
    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    let ok = unsafe {
        CreateProcessW(
            exe_wide.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_SUSPENDED,
            std::ptr::null(),
            cwd_wide.as_ptr(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        unsafe {
            CloseHandle(job);
        }
        return Err(RunnerError::Spawn(format!(
            "não consegui iniciar o executável {}",
            exe_path.display()
        )));
    }

    let assigned = unsafe { AssignProcessToJobObject(job, pi.hProcess) };
    if assigned == 0 {
        unsafe {
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
            CloseHandle(job);
        }
        return Err(RunnerError::Spawn(
            "não consegui colocar o processo no Job Object".to_string(),
        ));
    }
    unsafe {
        ResumeThread(pi.hThread);
    }

    // Espera o job esvaziar (todos os descendentes terminaram).
    let mut still_active = false;
    let mut cancelled = false;
    loop {
        if cancel.load(Ordering::SeqCst) {
            cancelled = true;
            still_active = true;
            break;
        }
        let mut acc: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
        let q = unsafe {
            QueryInformationJobObject(
                job,
                JobObjectBasicAccountingInformation,
                &mut acc as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION as *mut core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        };
        if q != 0 && acc.ActiveProcesses == 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }

    let playtime = start.elapsed().as_secs();

    // Código de saída do processo principal (259 = STILL_ACTIVE).
    let mut code: u32 = 0;
    let ok = unsafe { GetExitCodeProcess(pi.hProcess, &mut code) };
    let exit_code = if ok != 0 && code != 259 {
        Some(code)
    } else {
        None
    };

    unsafe {
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        CloseHandle(job);
    }

    Ok((playtime, exit_code, still_active, cancelled))
}

fn count_save_sources(cache_root: &Path, index: &Index, id: &str) -> u64 {
    let Some(game) = index.games.iter().find(|g| g.id == id) else {
        return 0;
    };
    let auto_count = find_auto_save_dirs(&cache_root.join(&game.folder)).len() as u64;
    auto_count.saturating_add(game.save_paths.len() as u64)
}

/// Verifica se o executável está em uso tentando abri-lo com acesso de escrita.
/// No Windows, erro 32 (`ERROR_SHARING_VIOLATION`) indica que o processo ainda está aberto.
pub fn is_exe_running(exe_path: &Path) -> bool {
    #[cfg(windows)]
    {
        if !exe_path.is_file() {
            return false;
        }
        match std::fs::OpenOptions::new().write(true).open(exe_path) {
            Ok(_) => false,
            Err(e) => e.raw_os_error() == Some(32),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = exe_path;
        false
    }
}

/// Recupera sessões com `in_use` ou `pending_saves` ao abrir o launcher.
pub fn recover_cache_entries(
    config: &Config,
    index: &Index,
    cancel: &AtomicBool,
) -> Result<RecoveryReport, RunnerError> {
    recover_cache_entries_inner(config, index, None, cancel)
}

/// Versão HTTP WebDAV de `recover_cache_entries`: envia alterações e saves pendentes via `CloudHttpClient`.
pub fn recover_cache_entries_http(
    client: &CloudHttpClient,
    config: &Config,
    index: &Index,
    cancel: &AtomicBool,
) -> Result<RecoveryReport, RunnerError> {
    recover_cache_entries_inner(config, index, Some(client), cancel)
}

fn recover_cache_entries_inner(
    config: &Config,
    index: &Index,
    http_client: Option<&CloudHttpClient>,
    cancel: &AtomicBool,
) -> Result<RecoveryReport, RunnerError> {
    let cache_root = Path::new(&config.cache_root);
    let state = load_cache_state(cache_root)?;
    let candidates: Vec<_> = state
        .entries
        .iter()
        .filter(|e| e.in_use || e.pending_saves)
        .cloned()
        .collect();

    let mut report = RecoveryReport::default();
    let mut to_sync: Vec<(String, String, String)> = Vec::new();

    for entry in candidates {
        let game = index.games.iter().find(|g| g.id == entry.id);
        let exe_rel = game.and_then(|g| {
            g.exe_override
                .as_ref()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| g.exe_auto.as_ref().filter(|s| !s.trim().is_empty()))
        });
        if let Some(rel) = exe_rel {
            let exe_path = cache_root.join(&entry.folder).join(rel);
            if is_exe_running(&exe_path) {
                report.still_running.push(entry.id);
                continue;
            }
        }
        let title = game
            .map(|g| g.title.clone())
            .unwrap_or_else(|| entry.folder.clone());
        to_sync.push((entry.id, entry.folder, title));
    }

    for (id, folder, title) in to_sync {
        {
            let mut st = load_cache_state(cache_root)?;
            if let Some(e) = st.entries.iter_mut().find(|e| e.id == id) {
                e.in_use = false;
            }
            save_cache_state(cache_root, &st)?;
        }

        // Pasta do jogo: envia só o que mudou desde o manifesto (só leitura local).
        let folder_sync = match http_client {
            Some(c) => sync_game_folder_http(c, config, &id, &folder, cancel, &mut |_| {}),
            None => sync_game_folder(config, &id, &folder, cancel, &mut |_| {}),
        };
        let folder_ok = folder_sync.errors.is_empty()
            && folder_sync
                .report
                .as_ref()
                .map(|r| r.errors.is_empty())
                .unwrap_or(true);
        if !folder_ok {
            report.errors.push(format!(
                "não consegui enviar as alterações de '{}' para a nuvem",
                title
            ));
            continue;
        }

        let sync = match http_client {
            Some(c) => sync_all_saves_http(c, config, index, &id, cancel),
            None => sync_all_saves(config, index, &id, cancel),
        };
        if sync.has_errors() {
            report.errors.extend(sync.errors);
            continue;
        }

        let mut temporary = false;
        {
            let mut st = load_cache_state(cache_root)?;
            if let Some(e) = st.entries.iter_mut().find(|e| e.id == id) {
                e.pending_saves = false;
                temporary = e.temporary;
            }
            save_cache_state(cache_root, &st)?;
        }

        match &config.cache_policy {
            CachePolicy::None => {
                let _ = apply_after_close(config, &id);
            }
            _ => {
                if temporary {
                    let _ = remove_temporary(config, &id);
                } else {
                    let _ = enforce_policy(config, &report.still_running);
                }
            }
        }
        report.synced_games.push((id, title));
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::{save_cache_state, CacheEntry, CacheEntryState, CacheState};
    use crate::index::{Game, INDEX_VERSION};
    use std::fs;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "cloudstage_runner_unit_{}_{}_{}",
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

    #[cfg(windows)]
    #[test]
    fn is_exe_running_detects_sharing_violation() {
        use std::os::windows::fs::OpenOptionsExt;

        let base = temp_dir("exe_lock");
        let exe = base.join("game.exe");
        fs::write(&exe, b"MZ").unwrap();

        {
            let _lock = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&exe)
                .unwrap();
            assert!(is_exe_running(&exe));
        }

        assert!(!is_exe_running(&exe));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn recover_cache_entries_clears_and_syncs_when_not_running() {
        let base = temp_dir("recover");
        let lib = base.join("lib");
        let cache = base.join("cache");
        fs::create_dir_all(lib.join("GameA")).unwrap();
        fs::create_dir_all(cache.join("GameA").join("saves")).unwrap();
        fs::write(cache.join("GameA").join("game.exe"), b"exe").unwrap();
        fs::write(cache.join("GameA").join("saves").join("slot1.dat"), b"save1").unwrap();

        let state = CacheState {
            version: 1,
            entries: vec![CacheEntry {
                id: "game-a".to_string(),
                folder: "GameA".to_string(),
                size_bytes: 100,
                state: CacheEntryState::Ready,
                last_used: 10,
                staged_at: 10,
                in_use: true,
                pending_saves: true,
                temporary: false,
            }],
        };
        save_cache_state(&cache, &state).unwrap();

        let config = Config::new(lib.display().to_string(), cache.display().to_string());
        let index = Index {
            version: INDEX_VERSION,
            library_root: lib.display().to_string(),
            scanned_at: 10,
            games: vec![Game {
                id: "game-a".to_string(),
                folder: "GameA".to_string(),
                title: "Game A".to_string(),
                size_bytes: 100,
                file_count: 1,
                exe_candidates: vec!["game.exe".to_string()],
                exe_auto: Some("game.exe".to_string()),
                exe_override: None,
                save_paths: Vec::new(),
                cover: None,
                playtime_secs: 0,
                max_mtime: None,
            }],
        };

        let cancel = AtomicBool::new(false);
        let rep = recover_cache_entries(&config, &index, &cancel).unwrap();
        assert!(rep.still_running.is_empty());
        assert_eq!(rep.synced_games, vec![("game-a".to_string(), "Game A".to_string())]);
        assert!(lib.join("GameA").join("saves").join("slot1.dat").is_file());

        let after = load_cache_state(&cache).unwrap();
        assert!(!after.entries[0].in_use);
        assert!(!after.entries[0].pending_saves);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn cleanup_waits_for_folder_and_saves_sync() {
        assert!(should_cleanup_after_close(true, true));
        assert!(
            !should_cleanup_after_close(true, false),
            "envio da pasta falhou: não pode limpar o cache"
        );
        assert!(
            !should_cleanup_after_close(false, true),
            "saves falharam: não pode limpar o cache"
        );
    }

    #[test]
    fn folder_sync_failure_blocks_cleanup() {
        // Destino na nuvem bloqueado por um arquivo no lugar da pasta: o envio falha.
        let base = temp_dir("folder_fail");
        let lib = base.join("lib");
        let cache = base.join("cache");
        fs::create_dir_all(&lib).unwrap();
        fs::create_dir_all(cache.join("GameA")).unwrap();
        fs::write(cache.join("GameA").join("novo.bin"), b"dados").unwrap();
        fs::write(lib.join("GameA"), b"isto e um arquivo, nao uma pasta").unwrap();

        let config = Config::new(lib.display().to_string(), cache.display().to_string());
        let cancel = AtomicBool::new(false);
        let outcome = sync_game_folder(&config, "game-a", "GameA", &cancel, &mut |_| {});
        let folder_ok = outcome.errors.is_empty()
            && outcome
                .report
                .as_ref()
                .map(|r| r.errors.is_empty())
                .unwrap_or(true);
        assert!(!folder_ok, "destino bloqueado deve gerar erro no envio");
        assert!(
            !should_cleanup_after_close(true, folder_ok),
            "com erro no envio o cache não pode ser apagado"
        );
        fs::remove_dir_all(&base).unwrap();
    }
}


