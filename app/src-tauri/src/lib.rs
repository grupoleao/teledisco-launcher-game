use cloudstage_engine::cache::{
    dir_size, enforce_policy, free_space_bytes, list_unregistered_cache_folders, load_cache_state,
    preload_game, remove_game, resolve_cache_path, upload_new_game, CacheEntryState, CacheState,
};
use cloudstage_engine::config::{
    load_config, normalize_cache_root, save_config, validate_config, CachePolicy, Config,
    CONFIG_VERSION, DEFAULT_BUFFER_MB, DEFAULT_LIMIT_GB, DEFAULT_THREADS,
};
use cloudstage_engine::index::{load_index, save_index, Index, INDEX_VERSION};
use cloudstage_engine::runner::{
    is_exe_running, play_local_only, play_with_events, recover_cache_entries, PlayPhase,
};
use cloudstage_engine::scanner::{
    make_unique_id, measure_game_folder, scan_library_with_progress, scan_single_game,
    upsert_scanned_game, FolderSnapshot,
};
use cloudstage_engine::Progress;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{Emitter, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

const CONFIG_VALIDATION_TIMEOUT: Duration = Duration::from_secs(30);
const STABILITY_CHECK_INTERVAL: Duration = Duration::from_secs(30);
/// Tempo máximo de medição de uma pasta (timeout -> estado desconhecido, nunca bloqueia).
const STABILITY_MEASURE_TIMEOUT: Duration = Duration::from_secs(60);

/// Item de jogo retornado para a interface.
#[derive(Debug, Clone, Serialize)]
pub struct GameCard {
    pub id: String,
    pub folder: String,
    pub title: String,
    pub size_bytes: u64,
    pub exe: Option<String>,
    pub playtime_secs: u64,
    pub cache_status: String,
    /// "unknown" | "stable" | "unstable"
    pub stability: String,
    pub is_running: bool,
}

/// Resultado do comando `remove_from_cache` (atualiza o card sem recarregar a biblioteca).
#[derive(Debug, Clone, Serialize)]
pub struct RemoveResult {
    pub cache_summary: Option<CacheSummary>,
    pub gone: bool,
    pub cache_status: Option<String>,
    pub stability: Option<String>,
}

/// Evento de progresso da varredura da biblioteca (`scan-progress`).
#[derive(Debug, Clone, Serialize)]
pub struct ScanProgressPayload {
    pub done: u64,
    pub total: u64,
}

/// Resumo de uso e espaço livre do cache SSD.
#[derive(Debug, Clone, Serialize)]
pub struct CacheSummary {
    pub used_bytes: u64,
    pub limit_gb: Option<u64>,
    pub policy_mode: String,
    pub free_bytes: Option<u64>,
}

/// Resposta do comando `list_games`.
#[derive(Debug, Clone, Serialize)]
pub struct LibraryResponse {
    pub index_found: bool,
    pub config_found: bool,
    pub base_dir: String,
    pub message: Option<String>,
    pub games: Vec<GameCard>,
    pub cache_summary: Option<CacheSummary>,
    pub running_game_id: Option<String>,
    pub auto_upload_new: bool,
    pub policy_mode: String,
}

/// DTO de configuração exposto para a UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigDto {
    pub library_root: String,
    pub cache_root: String,
    pub threads: usize,
    pub policy_mode: String,
    pub policy_value: u64,
    #[serde(default)]
    pub auto_upload_new: bool,
}

/// Resultado da varredura da biblioteca.
#[derive(Debug, Clone, Serialize)]
pub struct ScanSummary {
    pub game_count: usize,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
}

/// Evento de mudança de fase da execução (`play-status`).
#[derive(Debug, Clone, Serialize)]
pub struct PlayStatusPayload {
    pub phase: String,
    pub message: String,
    pub game_id: Option<String>,
    pub files_done: Option<u64>,
    pub files_total: Option<u64>,
    pub playtime_secs: Option<u64>,
    pub cache_status: Option<String>,
    pub saves_synced: Option<bool>,
    pub cache_summary: Option<CacheSummary>,
}

/// Atualização de estabilidade de um jogo na nuvem (`stability-updated`).
#[derive(Debug, Clone, Serialize)]
pub struct GameStabilityUpdate {
    pub id: String,
    /// "unknown" | "stable" | "unstable"
    pub stability: String,
    pub size_bytes: u64,
}

/// Resultado da recuperação ao abrir o launcher.
#[derive(Debug, Clone, Serialize)]
pub struct RecoveryResponse {
    pub still_running: Vec<String>,
    pub synced_games: Vec<(String, String)>,
    pub errors: Vec<String>,
}

/// Evento de progresso de cópia (`stage-progress`).
#[derive(Debug, Clone, Serialize)]
pub struct StageProgressPayload {
    pub percent: f64,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub mb_per_s: f64,
    pub eta_secs: Option<f64>,
    pub current_file: Option<String>,
    pub files_done: u64,
    pub files_total: u64,
    pub active_files: Vec<String>,
}

/// Evento de progresso de transferência no card (`transfer-progress`).
#[derive(Debug, Clone, Serialize)]
pub struct TransferProgressPayload {
    pub id: String,
    pub orig_id: Option<String>,
    pub kind: String,
    pub percent: f64,
    pub files_done: u64,
    pub files_total: u64,
    pub mb_per_s: f64,
}

/// Evento de conclusão de transferência no card (`transfer-finished`).
#[derive(Debug, Clone, Serialize)]
pub struct TransferFinishedPayload {
    pub id: String,
    pub orig_id: Option<String>,
    pub kind: String,
    pub ok: bool,
    pub cancelled: bool,
    pub cache_status: Option<String>,
    pub message: Option<String>,
    pub cache_summary: Option<CacheSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransferKind {
    StagePlay,
    Preload,
    Upload,
}

#[derive(Debug, Clone)]
struct ActiveTransfer {
    id: String,
    folder: String,
    title: String,
    kind: TransferKind,
    cancel: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StabilityState {
    Unknown,
    Stable,
    Unstable,
}

fn stability_label(state: StabilityState) -> &'static str {
    match state {
        StabilityState::Unknown => "unknown",
        StabilityState::Stable => "stable",
        StabilityState::Unstable => "unstable",
    }
}

/// Status de cache considerado local (jogo já está no SSD; não depende de estabilidade da nuvem).
fn is_local_cache_status(cache_status: &str) -> bool {
    matches!(cache_status, "ready" | "uploading" | "local_only" | "new_ssd")
}

#[derive(Debug, Clone)]
struct StabilityEntry {
    last: Option<FolderSnapshot>,
    state: StabilityState,
}

/// Aplica uma medição: sem medição anterior -> Unknown; igual à anterior -> Stable;
/// diferente -> Unstable (atualiza a última medição).
fn apply_measurement(entry: &mut StabilityEntry, snap: FolderSnapshot) -> StabilityState {
    match entry.last {
        None => {
            entry.last = Some(snap);
            entry.state = StabilityState::Unknown;
        }
        Some(prev) => {
            if prev == snap {
                entry.state = StabilityState::Stable;
            } else {
                entry.state = StabilityState::Unstable;
                entry.last = Some(snap);
            }
        }
    }
    entry.state
}

/// Resultado de uma medição (None = timeout/erro -> Unknown, nunca bloqueia).
fn apply_stability(entry: &mut StabilityEntry, measured: Option<FolderSnapshot>) -> StabilityState {
    match measured {
        Some(snap) => apply_measurement(entry, snap),
        None => {
            entry.state = StabilityState::Unknown;
            entry.state
        }
    }
}

/// Estado compartilhado para controlar execução única, scan, estabilidade e transferências.
pub struct PlayState {
    running: Arc<AtomicBool>,
    running_game_id: Arc<Mutex<Option<String>>>,
    staging: Arc<AtomicBool>,
    scanning: Arc<AtomicBool>,
    allow_close: Arc<AtomicBool>,
    cancel: Mutex<Arc<AtomicBool>>,
    transfer: Arc<Mutex<Option<ActiveTransfer>>>,
    stability: Arc<Mutex<HashMap<String, StabilityEntry>>>,
    stability_worker_started: AtomicBool,
}

impl Default for PlayState {
    fn default() -> Self {
        Self {
            running: Arc::new(AtomicBool::new(false)),
            running_game_id: Arc::new(Mutex::new(None)),
            staging: Arc::new(AtomicBool::new(false)),
            scanning: Arc::new(AtomicBool::new(false)),
            allow_close: Arc::new(AtomicBool::new(false)),
            cancel: Mutex::new(Arc::new(AtomicBool::new(false))),
            transfer: Arc::new(Mutex::new(None)),
            stability: Arc::new(Mutex::new(HashMap::new())),
            stability_worker_started: AtomicBool::new(false),
        }
    }
}

struct TransferGuard {
    slot: Arc<Mutex<Option<ActiveTransfer>>>,
    done: Arc<AtomicBool>,
}

impl Drop for TransferGuard {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.slot.lock() {
            *guard = None;
        }
    }
}

fn try_begin_transfer(
    slot: &Arc<Mutex<Option<ActiveTransfer>>>,
    id: &str,
    folder: &str,
    title: &str,
    kind: TransferKind,
    cancel: Arc<AtomicBool>,
) -> Result<TransferGuard, String> {
    let mut guard = slot
        .lock()
        .map_err(|_| "Erro interno ao acessar transferência ativa.".to_string())?;
    if let Some(active) = guard.as_ref() {
        return Err(format!("Já existe uma transferência em andamento: {}", active.title));
    }
    let done = Arc::new(AtomicBool::new(false));
    *guard = Some(ActiveTransfer {
        id: id.to_string(),
        folder: folder.to_string(),
        title: title.to_string(),
        kind,
        cancel,
        done: Arc::clone(&done),
    });
    Ok(TransferGuard {
        slot: Arc::clone(slot),
        done,
    })
}

fn cancel_matching_transfer_and_wait(
    slot: &Arc<Mutex<Option<ActiveTransfer>>>,
    id: &str,
    folder: &str,
    expected_kind: TransferKind,
) -> bool {
    let active = {
        let Ok(guard) = slot.lock() else {
            return false;
        };
        guard.as_ref().and_then(|t| {
            if t.kind == expected_kind && (t.id == id || (!folder.is_empty() && t.folder == folder))
            {
                Some((Arc::clone(&t.cancel), Arc::clone(&t.done)))
            } else {
                None
            }
        })
    };

    if let Some((cancel_flag, done_flag)) = active {
        cancel_flag.store(true, Ordering::SeqCst);
        let start = std::time::Instant::now();
        while !done_flag.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(25));
        }
        true
    } else {
        false
    }
}

/// Garante que um flag booleano volte para `false` ao sair do escopo.
struct FlagGuard(Arc<AtomicBool>);

impl Drop for FlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Garante limpeza do `running_game_id` ao sair do escopo.
struct RunningGameGuard {
    running: Arc<AtomicBool>,
    running_game_id: Arc<Mutex<Option<String>>>,
}

impl Drop for RunningGameGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.running_game_id.lock() {
            *guard = None;
        }
        self.running.store(false, Ordering::SeqCst);
    }
}

/// Resolve a pasta base: `CLOUDSTAGE_DIR` (se definida e não vazia) ou a pasta do executável.
fn resolve_base_dir() -> Result<PathBuf, String> {
    if let Ok(dir) = std::env::var("CLOUDSTAGE_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    let exe = std::env::current_exe()
        .map_err(|e| format!("Não foi possível localizar a pasta do executável: {}", e))?;
    let parent = exe
        .parent()
        .ok_or_else(|| "Pasta do executável inválida.".to_string())?;
    Ok(parent.to_path_buf())
}

fn emit_status(app: &tauri::AppHandle, phase: &str, message: impl Into<String>, game_id: Option<&str>) {
    let _ = app.emit(
        "play-status",
        PlayStatusPayload {
            phase: phase.to_string(),
            message: message.into(),
            game_id: game_id.map(|s| s.to_string()),
            files_done: None,
            files_total: None,
            playtime_secs: None,
            cache_status: None,
            saves_synced: None,
            cache_summary: None,
        },
    );
}

fn emit_status_payload(app: &tauri::AppHandle, payload: PlayStatusPayload) {
    let _ = app.emit("play-status", payload);
}

fn format_playtime(secs: u64) -> String {
    if secs < 60 {
        format!("{}s", secs)
    } else if secs < 3600 {
        format!("{}min {}s", secs / 60, secs % 60)
    } else {
        format!("{}h {}min", secs / 3600, (secs % 3600) / 60)
    }
}

fn build_cache_info(config_path: &Path) -> (HashMap<String, CacheEntryState>, Option<CacheSummary>) {
    if !config_path.is_file() {
        return (HashMap::new(), None);
    }
    let config = match load_config(config_path) {
        Ok(c) => c,
        Err(_) => return (HashMap::new(), None),
    };

    let cache_root = Path::new(&config.cache_root);
    let state = load_cache_state(cache_root).unwrap_or_else(|_| CacheState::empty());

    let mut status_map = HashMap::new();
    for entry in &state.entries {
        status_map.insert(entry.id.clone(), entry.state.clone());
    }
    // Soma real dos arquivos no cache, incluindo cópias em andamento (`.cstage.part`).
    let used_bytes = dir_size(cache_root);

    let (policy_mode, limit_gb) = match &config.cache_policy {
        CachePolicy::None => ("none".to_string(), None),
        CachePolicy::KeepLast { .. } => ("keep_last".to_string(), None),
        CachePolicy::LimitGb { gb } => ("limit_gb".to_string(), Some(*gb)),
    };

    let free_bytes = free_space_bytes(cache_root);
    let summary = CacheSummary {
        used_bytes,
        limit_gb,
        policy_mode,
        free_bytes,
    };

    (status_map, Some(summary))
}

fn ensure_stability_worker(app: &tauri::AppHandle, state: &PlayState) {
    if state
        .stability_worker_started
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }

    let app_handle = app.clone();
    let stability = Arc::clone(&state.stability);
    // Pastas com medição em andamento (evita acumular threads se uma pasta travar).
    let in_flight: Arc<Mutex<std::collections::HashSet<String>>> =
        Arc::new(Mutex::new(std::collections::HashSet::new()));

    std::thread::spawn(move || loop {
        std::thread::sleep(STABILITY_CHECK_INTERVAL);

        let Ok(base_dir) = resolve_base_dir() else {
            continue;
        };
        let config_path = base_dir.join("config.json");
        let index_path = base_dir.join("library_index.json");
        if !config_path.is_file() || !index_path.is_file() {
            continue;
        }
        let Ok(config) = load_config(&config_path) else {
            continue;
        };
        let Ok(index) = load_index(&index_path) else {
            continue;
        };
        let (cache_map, _) = build_cache_info(&config_path);

        // Jogos para medir: não prontos no SSD e ainda não estáveis.
        let pending: Vec<(String, String)> = {
            let Ok(guard) = stability.lock() else {
                continue;
            };
            index
                .games
                .iter()
                .filter_map(|g| {
                    let is_ready = matches!(cache_map.get(&g.id), Some(CacheEntryState::Ready));
                    if is_ready {
                        return None;
                    }
                    let stable = guard
                        .get(&g.id)
                        .map(|e| e.state == StabilityState::Stable)
                        .unwrap_or(false);
                    if stable {
                        return None;
                    }
                    Some((g.id.clone(), g.folder.clone()))
                })
                .collect()
        };

        if pending.is_empty() {
            continue;
        }

        let lib_root = PathBuf::from(&config.library_root);
        let mut updates = Vec::new();
        // Uma pasta por vez, com timeout por pasta.
        for (id, folder) in pending {
            if in_flight.lock().map(|s| s.contains(&id)).unwrap_or(true) {
                continue;
            }
            if let Ok(mut s) = in_flight.lock() {
                s.insert(id.clone());
            }
            let game_dir = lib_root.join(&folder);
            let (tx, rx) = std::sync::mpsc::channel();
            let in_flight_cb = Arc::clone(&in_flight);
            let id_cb = id.clone();
            std::thread::spawn(move || {
                let res = measure_game_folder(&game_dir);
                if let Ok(mut s) = in_flight_cb.lock() {
                    s.remove(&id_cb);
                }
                let _ = tx.send(res);
            });
            let measured = match rx.recv_timeout(STABILITY_MEASURE_TIMEOUT) {
                Ok(Ok(snap)) => Some(snap),
                _ => None, // timeout ou erro -> desconhecido (nunca bloqueia)
            };

            let (prev_state, prev_size, new_state, new_size) = {
                let Ok(mut guard) = stability.lock() else {
                    continue;
                };
                let entry = guard.entry(id.clone()).or_insert(StabilityEntry {
                    last: None,
                    state: StabilityState::Unknown,
                });
                let prev_state = entry.state;
                let prev_size = entry.last.map(|s| s.size_bytes);
                let new_state = apply_stability(entry, measured);
                let new_size = entry.last.map(|s| s.size_bytes).unwrap_or(0);
                (prev_state, prev_size, new_state, new_size)
            };
            if new_state != prev_state || Some(new_size) != prev_size {
                updates.push(GameStabilityUpdate {
                    id,
                    stability: stability_label(new_state).to_string(),
                    size_bytes: new_size,
                });
            }
        }

        if !updates.is_empty() {
            let _ = app_handle.emit("stability-updated", updates);
        }
    });
}

fn cache_state_label(s: &CacheEntryState) -> &'static str {
    match s {
        CacheEntryState::Ready => "ready",
        CacheEntryState::Staging => "staging",
        CacheEntryState::Uploading => "uploading",
        CacheEntryState::LocalOnly => "local_only",
    }
}

/// Lê `library_index.json`, `cache_state.json` e subpastas não registradas do `cache_root`.
#[tauri::command]
fn list_games(app: tauri::AppHandle, state: tauri::State<'_, PlayState>) -> Result<LibraryResponse, String> {
    ensure_stability_worker(&app, &state);

    let base_dir = resolve_base_dir()?;
    let index_path = base_dir.join("library_index.json");
    let config_path = base_dir.join("config.json");
    let config_found = config_path.is_file();

    let (cache_map, cache_summary) = build_cache_info(&config_path);
    let loaded_cfg = if config_found {
        load_config(&config_path).ok()
    } else {
        None
    };
    let auto_upload_new = loaded_cfg.as_ref().map(|c| c.auto_upload_new).unwrap_or(false);
    let policy_mode = cache_summary
        .as_ref()
        .map(|s| s.policy_mode.clone())
        .unwrap_or_else(|| "limit_gb".to_string());

    let running_game_id = state
        .running_game_id
        .lock()
        .ok()
        .and_then(|g| g.clone());

    let mut games: Vec<GameCard> = Vec::new();
    let mut seen_folders: std::collections::HashSet<String> = std::collections::HashSet::new();
    let index_found = index_path.is_file();

    if index_found {
        let index = load_index(&index_path).map_err(|e| e.to_string())?;
        let mut stability_guard = state
            .stability
            .lock()
            .map_err(|_| "Erro interno ao acessar estabilidade.".to_string())?;

        for g in index.games {
            seen_folders.insert(g.folder.clone());
            let exe = g
                .exe_override
                .filter(|s| !s.trim().is_empty())
                .or_else(|| g.exe_auto.filter(|s| !s.trim().is_empty()));
            let cache_status = match cache_map.get(&g.id) {
                Some(st) => cache_state_label(st),
                None => "cloud",
            }
            .to_string();

            let stability = if is_local_cache_status(&cache_status) {
                "stable".to_string()
            } else {
                let entry = stability_guard.entry(g.id.clone()).or_insert_with(|| StabilityEntry {
                    last: Some(FolderSnapshot {
                        size_bytes: g.size_bytes,
                        file_count: g.file_count,
                    }),
                    state: StabilityState::Unknown,
                });
                stability_label(entry.state).to_string()
            };
            let is_running = running_game_id.as_deref() == Some(g.id.as_str());

            games.push(GameCard {
                id: g.id,
                folder: g.folder,
                title: g.title,
                size_bytes: g.size_bytes,
                exe,
                playtime_secs: g.playtime_secs,
                cache_status,
                stability,
                is_running,
            });
        }
    }

    if let Some(cfg) = loaded_cfg.as_ref() {
        let cache_root = Path::new(&cfg.cache_root);
        let cache_state = load_cache_state(cache_root).unwrap_or_else(|_| CacheState::empty());

        // Entradas `uploading` ou `local_only` registradas no cache_state, mas ainda fora do índice.
        for entry in &cache_state.entries {
            if seen_folders.contains(&entry.folder) {
                continue;
            }
            if matches!(
                entry.state,
                CacheEntryState::Uploading | CacheEntryState::LocalOnly
            ) {
                seen_folders.insert(entry.folder.clone());
                let scanned = scan_single_game(cache_root, &entry.folder).ok();
                let title = scanned
                    .as_ref()
                    .map(|s| s.title.clone())
                    .unwrap_or_else(|| entry.folder.clone());
                let size_bytes = scanned
                    .as_ref()
                    .map(|s| s.size_bytes)
                    .unwrap_or(entry.size_bytes);
                let exe = scanned.and_then(|s| s.exe_auto);
                let is_running = running_game_id.as_deref() == Some(entry.id.as_str());
                games.push(GameCard {
                    id: entry.id.clone(),
                    folder: entry.folder.clone(),
                    title,
                    size_bytes,
                    exe,
                    playtime_secs: 0,
                    cache_status: cache_state_label(&entry.state).to_string(),
                    stability: "stable".to_string(),
                    is_running,
                });
            }
        }

        // Subpastas diretas do cache_root ainda não registradas no cache_state -> "Novo no SSD".
        if let Ok(unregistered) = list_unregistered_cache_folders(cache_root, &cache_state) {
            for folder in unregistered {
                if seen_folders.contains(&folder) {
                    continue;
                }
                if let Ok(scanned) = scan_single_game(cache_root, &folder) {
                    let local_id = format!("local:{}", folder);
                    let is_running = running_game_id.as_deref() == Some(local_id.as_str());
                    games.push(GameCard {
                        id: local_id,
                        folder: scanned.folder,
                        title: scanned.title,
                        size_bytes: scanned.size_bytes,
                        exe: scanned.exe_auto,
                        playtime_secs: 0,
                        cache_status: "new_ssd".to_string(),
                        stability: "stable".to_string(),
                        is_running,
                    });
                }
            }
        }
    }

    games.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));

    let message = if !index_found && games.is_empty() {
        Some(format!(
            "Arquivo library_index.json não encontrado em {}. Configure as pastas e clique em \"Atualizar Biblioteca\".",
            base_dir.display()
        ))
    } else if index_found && games.is_empty() {
        Some("O arquivo library_index.json foi encontrado, mas não contém jogos.".to_string())
    } else {
        None
    };

    Ok(LibraryResponse {
        index_found,
        config_found,
        base_dir: base_dir.to_string_lossy().into_owned(),
        message,
        games,
        cache_summary,
        running_game_id,
        auto_upload_new,
        policy_mode,
    })
}

/// Carrega `config.json` para a tela de configurações (ou `None` se ainda não existir).
#[tauri::command]
fn get_config() -> Result<Option<ConfigDto>, String> {
    let base_dir = resolve_base_dir()?;
    let config_path = base_dir.join("config.json");
    if !config_path.is_file() {
        return Ok(None);
    }
    let cfg = load_config(&config_path).map_err(|e| e.to_string())?;
    let (policy_mode, policy_value) = match cfg.cache_policy {
        CachePolicy::None => ("none".to_string(), DEFAULT_LIMIT_GB),
        CachePolicy::KeepLast { count } => ("keep_last".to_string(), count as u64),
        CachePolicy::LimitGb { gb } => ("limit_gb".to_string(), gb),
    };
    Ok(Some(ConfigDto {
        library_root: cfg.library_root,
        cache_root: cfg.cache_root,
        threads: cfg.threads,
        policy_mode,
        policy_value,
        auto_upload_new: cfg.auto_upload_new,
    }))
}

fn build_config_from_dto(cfg: &ConfigDto, config_path: &Path) -> Result<(Config, String), String> {
    let cache_policy = match cfg.policy_mode.as_str() {
        "none" => CachePolicy::None,
        "keep_last" => CachePolicy::KeepLast {
            count: cfg.policy_value as usize,
        },
        "limit_gb" => CachePolicy::LimitGb {
            gb: cfg.policy_value,
        },
        other => {
            return Err(format!("Política de cache desconhecida: {}", other));
        }
    };

    let existing_buffer = if config_path.is_file() {
        load_config(config_path)
            .map(|c| c.buffer_mb)
            .unwrap_or(DEFAULT_BUFFER_MB)
    } else {
        DEFAULT_BUFFER_MB
    };

    let effective_cache = normalize_cache_root(&cfg.cache_root);
    let config = Config {
        version: CONFIG_VERSION,
        library_root: cfg.library_root.trim().to_string(),
        cache_root: effective_cache.clone(),
        threads: cfg.threads.clamp(0, usize::MAX),
        buffer_mb: existing_buffer,
        cache_policy,
        auto_upload_new: cfg.auto_upload_new,
    };
    Ok((config, effective_cache))
}

fn save_config_with_validator_timeout<F>(
    config_path: PathBuf,
    cfg: ConfigDto,
    timeout: Duration,
    validator: F,
) -> Result<String, String>
where
    F: FnOnce(&Config) -> Result<(), String> + Send + 'static,
{
    let (config, effective_cache) = build_config_from_dto(&cfg, &config_path)?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let res = (|| -> Result<String, String> {
            validator(&config)?;
            save_config(&config_path, &config).map_err(|e| e.to_string())?;
            Ok(effective_cache)
        })();
        let _ = tx.send(res);
    });

    match rx.recv_timeout(timeout) {
        Ok(res) => res,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            Err("A unidade demorou a responder. Tente de novo.".to_string())
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err("Falha interna ao validar a configuração.".to_string())
        }
    }
}

/// Valida com `validate_config` e salva `config.json` atomicamente em `spawn_blocking` (timeout de 30 s).
/// Devolve o caminho efetivo do `cache_root` (ex.: `D:\CloudStageCache` se o usuário escolheu `D:\`).
#[tauri::command]
async fn save_config_cmd(cfg: ConfigDto) -> Result<String, String> {
    let base_dir = resolve_base_dir()?;
    let config_path = base_dir.join("config.json");
    tauri::async_runtime::spawn_blocking(move || {
        save_config_with_validator_timeout(
            config_path,
            cfg,
            CONFIG_VALIDATION_TIMEOUT,
            |c| validate_config(c).map_err(|e| e.to_string()),
        )
    })
    .await
    .map_err(|e| format!("Falha interna ao salvar configuração: {}", e))?
}

/// Executa `scan_library` em thread separada preservando o índice anterior e salva `library_index.json`.
#[tauri::command]
async fn scan_library_cmd(
    app: tauri::AppHandle,
    state: tauri::State<'_, PlayState>,
) -> Result<ScanSummary, String> {
    if state
        .scanning
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("Já existe uma varredura da biblioteca em andamento.".to_string());
    }
    let scanning_flag = Arc::clone(&state.scanning);
    let stability = Arc::clone(&state.stability);

    tauri::async_runtime::spawn_blocking(move || {
        let _guard = FlagGuard(scanning_flag);
        let base_dir = resolve_base_dir()?;
        let config_path = base_dir.join("config.json");
        let index_path = base_dir.join("library_index.json");

        let config = load_config(&config_path).map_err(|e| e.to_string())?;
        let previous = if index_path.is_file() {
            Some(load_index(&index_path).map_err(|e| e.to_string())?)
        } else {
            None
        };

        let threads = if config.threads == 0 {
            DEFAULT_THREADS
        } else {
            config.threads
        };

        let app_prog = app.clone();
        let (new_index, report) = scan_library_with_progress(
            Path::new(&config.library_root),
            threads,
            previous.as_ref(),
            &mut |done, total| {
                let _ = app_prog.emit(
                    "scan-progress",
                    ScanProgressPayload {
                        done: done as u64,
                        total: total as u64,
                    },
                );
            },
        )
        .map_err(|e| e.to_string())?;

        save_index(&index_path, &new_index).map_err(|e| e.to_string())?;

        if let Ok(mut guard) = stability.lock() {
            for g in &new_index.games {
                let new_snap = FolderSnapshot {
                    size_bytes: g.size_bytes,
                    file_count: g.file_count,
                };
                let entry = guard.entry(g.id.clone()).or_insert(StabilityEntry {
                    last: None,
                    state: StabilityState::Unknown,
                });
                apply_measurement(entry, new_snap);
            }
        }

        Ok(ScanSummary {
            game_count: new_index.games.len(),
            warnings: report.warnings,
            errors: report
                .errors
                .into_iter()
                .map(|e| format!("{}: {}", e.game, e.message))
                .collect(),
        })
    })
    .await
    .map_err(|e| format!("Falha interna na tarefa de varredura: {}", e))?
}

/// Remove um jogo do cache SSD. Para `new_ssd`, `uploading` ou `local_only`, exige `force = true`.
#[tauri::command]
fn remove_from_cache(
    id: String,
    folder: Option<String>,
    force: Option<bool>,
    play_state: tauri::State<'_, PlayState>,
) -> Result<RemoveResult, String> {
    let base_dir = resolve_base_dir()?;
    let config_path = base_dir.join("config.json");
    let config = load_config(&config_path).map_err(|e| e.to_string())?;
    let force_remove = force.unwrap_or(false);

    if let Some(raw_folder) = id.strip_prefix("local:").or(folder.as_deref()) {
        if id.starts_with("local:") {
            if !force_remove {
                return Err("Confirmação necessária: este jogo ainda não está na nuvem.".to_string());
            }
            let target = resolve_cache_path(Path::new(&config.cache_root), raw_folder)
                .map_err(|e| e.to_string())?;
            if target.exists() {
                std::fs::remove_dir_all(&target)
                    .map_err(|e| format!("Não foi possível apagar {}: {}", target.display(), e))?;
            }
            let (_, cache_summary) = build_cache_info(&config_path);
            return Ok(RemoveResult {
                cache_summary,
                gone: true,
                cache_status: None,
                stability: None,
            });
        }
    }

    let state = load_cache_state(Path::new(&config.cache_root)).map_err(|e| e.to_string())?;
    if let Some(entry) = state.entries.iter().find(|e| e.id == id) {
        if entry.in_use {
            return Err("Não é possível remover: o jogo está em uso no momento.".to_string());
        }
        if entry.state == CacheEntryState::Staging {
            return Err("Não é possível remover: o jogo está sendo copiado para o SSD.".to_string());
        }
        if matches!(
            entry.state,
            CacheEntryState::Uploading | CacheEntryState::LocalOnly
        ) && !force_remove
        {
            return Err("Confirmação necessária: este jogo ainda não está na nuvem.".to_string());
        }
        if entry.pending_saves && !force_remove {
            return Err("Não é possível remover: o jogo possui saves pendentes de sincronização.".to_string());
        }
    }

    let report = remove_game(&config, &id, force_remove).map_err(|e| e.to_string())?;
    if !report.errors.is_empty() {
        return Err(report.errors.join("; "));
    }

    let (_, cache_summary) = build_cache_info(&config_path);
    let still_in_library = load_index(&base_dir.join("library_index.json"))
        .map(|idx| idx.games.iter().any(|g| g.id == id))
        .unwrap_or(false);
    if still_in_library {
        let stability = play_state
            .stability
            .lock()
            .ok()
            .and_then(|g| g.get(&id).map(|e| stability_label(e.state).to_string()))
            .unwrap_or_else(|| "unknown".to_string());
        Ok(RemoveResult {
            cache_summary,
            gone: false,
            cache_status: Some("cloud".to_string()),
            stability: Some(stability),
        })
    } else {
        Ok(RemoveResult {
            cache_summary,
            gone: true,
            cache_status: None,
            stability: None,
        })
    }
}

fn game_cache_status(config_path: &Path, id: &str) -> String {
    let (cache_map, _) = build_cache_info(config_path);
    match cache_map.get(id) {
        Some(st) => cache_state_label(st),
        None => "cloud",
    }
    .to_string()
}

fn load_or_empty_index(index_path: &Path, library_root: &str) -> Index {
    if index_path.is_file() {
        if let Ok(idx) = load_index(index_path) {
            return idx;
        }
    }
    Index {
        version: INDEX_VERSION,
        library_root: library_root.to_string(),
        scanned_at: 0,
        games: Vec::new(),
    }
}

fn spawn_upload_worker(
    app: tauri::AppHandle,
    transfer_slot: Arc<Mutex<Option<ActiveTransfer>>>,
    config: Config,
    config_path: PathBuf,
    index_path: PathBuf,
    orig_id: Option<String>,
    target_id: String,
    folder: String,
    title: String,
    cancel: Arc<AtomicBool>,
    transfer_guard: TransferGuard,
) {
    std::thread::spawn(move || {
        let _transfer_guard = transfer_guard;
        let _ = &transfer_slot;
        let app_cb = app.clone();
        let id_cb = target_id.clone();
        let orig_cb = orig_id.clone();

        let mut on_progress = move |p: &Progress| {
            let _ = app_cb.emit(
                "transfer-progress",
                TransferProgressPayload {
                    id: id_cb.clone(),
                    orig_id: orig_cb.clone(),
                    kind: "upload".to_string(),
                    percent: p.percent,
                    files_done: p.files_done,
                    files_total: p.files_total,
                    mb_per_s: p.mb_per_s,
                },
            );
        };

        let res = upload_new_game(&config, &target_id, &folder, Arc::clone(&cancel), &mut on_progress);
        match res {
            Ok(rep) if rep.completed => {
                let mut index = load_or_empty_index(&index_path, &config.library_root);
                let scan_res = upsert_scanned_game(
                    &mut index,
                    Path::new(&config.library_root),
                    &folder,
                    Some(&target_id),
                );
                let mut final_id = target_id.clone();
                if let Ok(game) = scan_res {
                    final_id = game.id;
                    let _ = save_index(&index_path, &index);
                }
                let _ = enforce_policy(&config, &[]);
                let (_, cache_summary) = build_cache_info(&config_path);
                let _ = app.emit(
                    "transfer-finished",
                    TransferFinishedPayload {
                        id: final_id,
                        orig_id,
                        kind: "upload".to_string(),
                        ok: true,
                        cancelled: false,
                        cache_status: Some("ready".to_string()),
                        message: Some(format!("\"{}\" enviado para a nuvem.", title)),
                        cache_summary,
                    },
                );
            }
            Ok(rep) => {
                let (_, cache_summary) = build_cache_info(&config_path);
                let _ = app.emit(
                    "transfer-finished",
                    TransferFinishedPayload {
                        id: target_id,
                        orig_id,
                        kind: "upload".to_string(),
                        ok: false,
                        cancelled: rep.cancelled,
                        cache_status: Some("local_only".to_string()),
                        message: Some(if rep.cancelled {
                            format!("Envio de \"{}\" cancelado (mantido só no SSD).", title)
                        } else {
                            format!("Falha no envio de \"{}\" (mantido só no SSD).", title)
                        }),
                        cache_summary,
                    },
                );
            }
            Err(e) => {
                let (_, cache_summary) = build_cache_info(&config_path);
                let _ = app.emit(
                    "transfer-finished",
                    TransferFinishedPayload {
                        id: target_id,
                        orig_id,
                        kind: "upload".to_string(),
                        ok: false,
                        cancelled: false,
                        cache_status: Some("local_only".to_string()),
                        message: Some(e.to_string()),
                        cache_summary,
                    },
                );
            }
        }
    });
}

/// Inicia a cópia (se necessária) e execução de um jogo em thread separada.
#[tauri::command]
fn play_game(
    app: tauri::AppHandle,
    state: tauri::State<'_, PlayState>,
    id: String,
    folder: Option<String>,
) -> Result<(), String> {
    if state
        .running
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("Já existe um jogo em execução ou sendo copiado.".to_string());
    }

    if let Ok(mut guard) = state.running_game_id.lock() {
        *guard = Some(id.clone());
    }
    let running_guard = RunningGameGuard {
        running: Arc::clone(&state.running),
        running_game_id: Arc::clone(&state.running_game_id),
    };
    let staging_flag = Arc::clone(&state.staging);
    let staging_guard = FlagGuard(Arc::clone(&staging_flag));

    let base_dir = resolve_base_dir()?;
    let config_path = base_dir.join("config.json");
    let index_path = base_dir.join("library_index.json");
    let config = load_config(&config_path).map_err(|e| e.to_string())?;
    let cache_root = Path::new(&config.cache_root);

    let folder_hint = folder
        .clone()
        .or_else(|| id.strip_prefix("local:").map(|s| s.to_string()))
        .unwrap_or_default();

    // Exceções de transferência ativa para o mesmo jogo:
    // Item 4: cancelar envio em andamento se clicar Jogar no mesmo jogo.
    // Item 7: cancelar pré-carregamento em andamento se clicar Jogar no mesmo jogo.
    let was_uploading = cancel_matching_transfer_and_wait(
        &state.transfer,
        &id,
        &folder_hint,
        TransferKind::Upload,
    );
    let _was_preloading = cancel_matching_transfer_and_wait(
        &state.transfer,
        &id,
        &folder_hint,
        TransferKind::Preload,
    );

    let cache_state = load_cache_state(cache_root).unwrap_or_else(|_| CacheState::empty());
    let local_entry = cache_state
        .entries
        .iter()
        .find(|e| e.id == id || (!folder_hint.is_empty() && e.folder == folder_hint))
        .cloned();
    let is_local_only = was_uploading
        || id.starts_with("local:")
        || local_entry
            .as_ref()
            .map(|e| matches!(e.state, CacheEntryState::LocalOnly | CacheEntryState::Uploading))
            .unwrap_or(false);

    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut guard_cancel = state
            .cancel
            .lock()
            .map_err(|_| "Erro interno ao preparar cancelamento.".to_string())?;
        *guard_cancel = Arc::clone(&cancel);
    }

    if is_local_only {
        let game_folder = local_entry
            .as_ref()
            .map(|e| e.folder.clone())
            .unwrap_or(folder_hint);
        let scan = scan_single_game(cache_root, &game_folder)?;
        let exe_rel = scan
            .exe_auto
            .ok_or_else(|| format!("Jogo '{}' sem executável detectado.", scan.title))?;
        let game_title = scan.title;
        let canonical_id = local_entry.map(|e| e.id).unwrap_or_else(|| {
            let idx = load_or_empty_index(&index_path, &config.library_root);
            let existing: std::collections::HashSet<String> =
                idx.games.iter().map(|g| g.id.clone()).collect();
            make_unique_id(&game_title, &existing)
        });
        let transfer_slot = Arc::clone(&state.transfer);

        std::thread::spawn(move || {
            let running_guard = running_guard;
            let _staging_guard = staging_guard;
            let app_phase = app.clone();
            let id_phase = id.clone();

            let mut on_phase = move |phase: PlayPhase| {
                if matches!(phase, PlayPhase::Running) {
                    emit_status(&app_phase, "running", "Em execução", Some(&id_phase));
                }
            };

            let res = play_local_only(
                &config,
                &canonical_id,
                &game_folder,
                &exe_rel,
                Arc::clone(&cancel),
                &mut on_phase,
            );
            drop(running_guard);

            match res {
                Ok(report) => {
                    let (_, cache_summary) = build_cache_info(&config_path);
                    emit_status_payload(
                        &app,
                        PlayStatusPayload {
                            phase: "finished".to_string(),
                            message: format!(
                                "Sessão encerrada ({})",
                                format_playtime(report.playtime_secs)
                            ),
                            game_id: Some(id.clone()),
                            files_done: None,
                            files_total: None,
                            playtime_secs: None,
                            cache_status: Some("local_only".to_string()),
                            saves_synced: Some(false),
                            cache_summary,
                        },
                    );

                    // Item 4: retoma envio da pasta inteira automaticamente (incremental).
                    let upload_cancel = Arc::new(AtomicBool::new(false));
                    if let Ok(tguard) = try_begin_transfer(
                        &transfer_slot,
                        &canonical_id,
                        &game_folder,
                        &game_title,
                        TransferKind::Upload,
                        Arc::clone(&upload_cancel),
                    ) {
                        spawn_upload_worker(
                            app,
                            transfer_slot,
                            config,
                            config_path,
                            index_path,
                            Some(id),
                            canonical_id,
                            game_folder,
                            game_title,
                            upload_cancel,
                            tguard,
                        );
                    }
                }
                Err(e) => {
                    emit_status(&app, "error", e.to_string(), Some(&id));
                }
            }
        });
        return Ok(());
    }

    if !index_path.is_file() {
        return Err(format!(
            "Arquivo library_index.json não encontrado em {}.",
            base_dir.display()
        ));
    }

    let mut index = load_index(&index_path).map_err(|e| e.to_string())?;
    let game_title = index
        .games
        .iter()
        .find(|g| g.id == id)
        .map(|g| g.title.clone())
        .unwrap_or_else(|| id.clone());
    let game_folder = index
        .games
        .iter()
        .find(|g| g.id == id)
        .map(|g| g.folder.clone())
        .unwrap_or_default();

    let already_ready = local_entry
        .as_ref()
        .map(|e| e.state == CacheEntryState::Ready)
        .unwrap_or(false);

    let transfer_guard = if already_ready {
        None
    } else {
        Some(try_begin_transfer(
            &state.transfer,
            &id,
            &game_folder,
            &game_title,
            TransferKind::StagePlay,
            Arc::clone(&cancel),
        )?)
    };

    staging_flag.store(true, Ordering::SeqCst);
    emit_status(&app, "staging", "Preparando arquivos do jogo...", Some(&id));

    std::thread::spawn(move || {
        let running_guard = running_guard;
        let _staging_guard = staging_guard;
        let mut transfer_guard = transfer_guard;
        let staging_cb = Arc::clone(&staging_flag);
        let app_cb = app.clone();
        let app_phase = app.clone();
        let id_phase = id.clone();

        let mut on_progress = move |p: &Progress| {
            let _ = app_cb.emit(
                "stage-progress",
                StageProgressPayload {
                    percent: p.percent,
                    bytes_done: p.bytes_done,
                    bytes_total: p.bytes_total,
                    mb_per_s: p.mb_per_s,
                    eta_secs: p.eta_secs,
                    current_file: p.current_file.clone(),
                    files_done: p.files_done,
                    files_total: p.files_total,
                    active_files: p.active_files.clone(),
                },
            );
        };

        let mut on_phase = move |phase: PlayPhase| match phase {
            PlayPhase::Staging => {
                emit_status(
                    &app_phase,
                    "staging",
                    "Preparando arquivos do jogo...",
                    Some(&id_phase),
                );
            }
            PlayPhase::Running => {
                staging_cb.store(false, Ordering::SeqCst);
                let _ = transfer_guard.take();
                emit_status(&app_phase, "running", "Em execução", Some(&id_phase));
            }
            PlayPhase::SyncingSaves {
                files_done,
                files_total,
            } => {
                emit_status_payload(
                    &app_phase,
                    PlayStatusPayload {
                        phase: "syncing_saves".to_string(),
                        message: "Enviando saves...".to_string(),
                        game_id: Some(id_phase.clone()),
                        files_done: Some(files_done),
                        files_total: Some(files_total),
                        playtime_secs: None,
                        cache_status: None,
                        saves_synced: None,
                        cache_summary: None,
                    },
                );
            }
        };

        let result = play_with_events(
            &config,
            &mut index,
            &id,
            Arc::clone(&cancel),
            &mut on_progress,
            &mut on_phase,
        );
        staging_flag.store(false, Ordering::SeqCst);

        match result {
            Ok(report) => {
                if let Err(e) = save_index(&index_path, &index) {
                    drop(running_guard);
                    emit_status(
                        &app,
                        "error",
                        format!("Jogo encerrado, mas falhou ao salvar índice: {}", e),
                        Some(&id),
                    );
                    return;
                }
                let game_snapshot = index.games.iter().find(|g| g.id == id).cloned();
                let playtime_secs = game_snapshot.as_ref().map(|g| g.playtime_secs);
                let cache_status = game_cache_status(&config_path, &id);
                let (_, cache_summary) = build_cache_info(&config_path);
                let msg = if report.saves_synced {
                    format!("Sessão encerrada ({})", format_playtime(report.playtime_secs))
                } else if !report.save_errors.is_empty() {
                    format!(
                        "Sessão encerrada ({}), mas erro nos saves: {}",
                        format_playtime(report.playtime_secs),
                        report.save_errors.join("; ")
                    )
                } else {
                    format!("Sessão encerrada ({})", format_playtime(report.playtime_secs))
                };
                drop(running_guard);
                emit_status_payload(
                    &app,
                    PlayStatusPayload {
                        phase: "finished".to_string(),
                        message: msg,
                        game_id: Some(id.clone()),
                        files_done: None,
                        files_total: None,
                        playtime_secs,
                        cache_status: Some(cache_status),
                        saves_synced: Some(report.saves_synced),
                        cache_summary,
                    },
                );
            }
            Err(e) => {
                drop(running_guard);
                emit_status(&app, "error", e.to_string(), Some(&id));
            }
        }
    });

    Ok(())
}

/// Pré-carrega um jogo da nuvem no SSD sem executá-lo.
#[tauri::command]
fn preload_game_cmd(
    app: tauri::AppHandle,
    state: tauri::State<'_, PlayState>,
    id: String,
) -> Result<(), String> {
    let base_dir = resolve_base_dir()?;
    let config_path = base_dir.join("config.json");
    let index_path = base_dir.join("library_index.json");
    let config = load_config(&config_path).map_err(|e| e.to_string())?;
    if matches!(config.cache_policy, CachePolicy::None) {
        return Err(
            "No modo sem cache o jogo seria apagado em seguida; mude a política nas Configurações."
                .to_string(),
        );
    }
    let index = load_index(&index_path).map_err(|e| e.to_string())?;
    let game = index
        .games
        .iter()
        .find(|g| g.id == id)
        .ok_or_else(|| format!("Jogo '{}' não encontrado no índice.", id))?;
    let title = game.title.clone();
    let folder = game.folder.clone();

    let cancel = Arc::new(AtomicBool::new(false));
    let transfer_guard = try_begin_transfer(
        &state.transfer,
        &id,
        &folder,
        &title,
        TransferKind::Preload,
        Arc::clone(&cancel),
    )?;

    std::thread::spawn(move || {
        let _transfer_guard = transfer_guard;
        let app_cb = app.clone();
        let id_cb = id.clone();

        let mut on_progress = move |p: &Progress| {
            let _ = app_cb.emit(
                "transfer-progress",
                TransferProgressPayload {
                    id: id_cb.clone(),
                    orig_id: None,
                    kind: "preload".to_string(),
                    percent: p.percent,
                    files_done: p.files_done,
                    files_total: p.files_total,
                    mb_per_s: p.mb_per_s,
                },
            );
        };

        let res = preload_game(&config, &index, &id, Arc::clone(&cancel), &mut on_progress);
        let cache_status = game_cache_status(&config_path, &id);
        let (_, cache_summary) = build_cache_info(&config_path);

        match res {
            Ok(rep) => {
                let _ = app.emit(
                    "transfer-finished",
                    TransferFinishedPayload {
                        id,
                        orig_id: None,
                        kind: "preload".to_string(),
                        ok: rep.ready,
                        cancelled: rep.report.cancelled,
                        cache_status: Some(cache_status),
                        message: Some(if rep.ready {
                            format!("\"{}\" pronto no SSD.", title)
                        } else if rep.report.cancelled {
                            format!("Pré-carregamento de \"{}\" cancelado.", title)
                        } else {
                            format!("Pré-carregamento de \"{}\" incompleto.", title)
                        }),
                        cache_summary,
                    },
                );
            }
            Err(e) => {
                let _ = app.emit(
                    "transfer-finished",
                    TransferFinishedPayload {
                        id,
                        orig_id: None,
                        kind: "preload".to_string(),
                        ok: false,
                        cancelled: false,
                        cache_status: Some(cache_status),
                        message: Some(e.to_string()),
                        cache_summary,
                    },
                );
            }
        }
    });

    Ok(())
}

/// Envia um jogo novo (`new_ssd` ou `local_only`) do SSD para a nuvem.
#[tauri::command]
fn upload_new_game_cmd(
    app: tauri::AppHandle,
    state: tauri::State<'_, PlayState>,
    id: String,
    folder: String,
) -> Result<(), String> {
    let base_dir = resolve_base_dir()?;
    let config_path = base_dir.join("config.json");
    let index_path = base_dir.join("library_index.json");
    let config = load_config(&config_path).map_err(|e| e.to_string())?;
    let cache_root = Path::new(&config.cache_root);

    let scan = scan_single_game(cache_root, &folder)?;
    let title = scan.title;
    let target_id = if let Some(_) = id.strip_prefix("local:") {
        let index = load_or_empty_index(&index_path, &config.library_root);
        let existing: std::collections::HashSet<String> =
            index.games.iter().map(|g| g.id.clone()).collect();
        make_unique_id(&title, &existing)
    } else {
        id.clone()
    };

    let cancel = Arc::new(AtomicBool::new(false));
    let transfer_guard = try_begin_transfer(
        &state.transfer,
        &target_id,
        &folder,
        &title,
        TransferKind::Upload,
        Arc::clone(&cancel),
    )?;

    spawn_upload_worker(
        app,
        Arc::clone(&state.transfer),
        config,
        config_path,
        index_path,
        Some(id),
        target_id,
        folder,
        title,
        cancel,
        transfer_guard,
    );

    Ok(())
}

/// Cancela a transferência ativa (pré-carregamento, envio para a nuvem ou stage_in).
#[tauri::command]
fn cancel_transfer(state: tauri::State<'_, PlayState>, id: Option<String>) -> Result<bool, String> {
    let guard = state
        .transfer
        .lock()
        .map_err(|_| "Erro interno ao acessar transferência ativa.".to_string())?;
    if let Some(active) = guard.as_ref() {
        if let Some(ref target) = id {
            if active.id != *target && active.folder != target.strip_prefix("local:").unwrap_or(target) {
                return Ok(false);
            }
        }
        active.cancel.store(true, Ordering::SeqCst);
        return Ok(true);
    }
    Ok(false)
}

/// Recupera sessões com `in_use` ou `pending_saves` ao abrir o launcher.
#[tauri::command]
async fn recover_on_startup(
    app: tauri::AppHandle,
    state: tauri::State<'_, PlayState>,
) -> Result<RecoveryResponse, String> {
    let running_flag = Arc::clone(&state.running);
    let running_game_id = Arc::clone(&state.running_game_id);

    tauri::async_runtime::spawn_blocking(move || {
        let base_dir = resolve_base_dir()?;
        let config_path = base_dir.join("config.json");
        let index_path = base_dir.join("library_index.json");
        if !config_path.is_file() || !index_path.is_file() {
            return Ok(RecoveryResponse {
                still_running: Vec::new(),
                synced_games: Vec::new(),
                errors: Vec::new(),
            });
        }

        let config = load_config(&config_path).map_err(|e| e.to_string())?;
        let index = load_index(&index_path).map_err(|e| e.to_string())?;
        let cancel = AtomicBool::new(false);
        let rep = recover_cache_entries(&config, &index, &cancel).map_err(|e| e.to_string())?;

        if let Some(first_running) = rep.still_running.first().cloned() {
            running_flag.store(true, Ordering::SeqCst);
            if let Ok(mut guard) = running_game_id.lock() {
                *guard = Some(first_running.clone());
            }

            if let Some(game) = index.games.iter().find(|g| g.id == first_running) {
                let exe_rel = game
                    .exe_override
                    .as_ref()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| game.exe_auto.as_ref().filter(|s| !s.trim().is_empty()))
                    .cloned();
                if let Some(rel) = exe_rel {
                    let exe_path = Path::new(&config.cache_root).join(&game.folder).join(rel);
                    let app_watch = app.clone();
                    let cfg_watch = config.clone();
                    let idx_watch = index.clone();
                    let cfg_path_watch = config_path.clone();
                    let rf = Arc::clone(&running_flag);
                    let rgid = Arc::clone(&running_game_id);

                    std::thread::spawn(move || {
                        while is_exe_running(&exe_path) {
                            std::thread::sleep(Duration::from_secs(2));
                        }
                        let cancel_w = AtomicBool::new(false);
                        let rec = recover_cache_entries(&cfg_watch, &idx_watch, &cancel_w);
                        if let Ok(mut guard) = rgid.lock() {
                            *guard = None;
                        }
                        rf.store(false, Ordering::SeqCst);

                        let cache_status = game_cache_status(&cfg_path_watch, &first_running);
                        let (_, cache_summary) = build_cache_info(&cfg_path_watch);
                        let saves_synced = rec
                            .as_ref()
                            .map(|r| r.synced_games.iter().any(|(gid, _)| gid == &first_running))
                            .unwrap_or(false);
                        emit_status_payload(
                            &app_watch,
                            PlayStatusPayload {
                                phase: "finished".to_string(),
                                message: "Sessão encerrada".to_string(),
                                game_id: Some(first_running),
                                files_done: None,
                                files_total: None,
                                playtime_secs: None,
                                cache_status: Some(cache_status),
                                saves_synced: Some(saves_synced),
                                cache_summary,
                            },
                        );
                    });
                }
            }
        }

        Ok(RecoveryResponse {
            still_running: rep.still_running,
            synced_games: rep.synced_games,
            errors: rep.errors,
        })
    })
    .await
    .map_err(|e| format!("Falha interna na recuperação ao iniciar: {}", e))?
}

/// Espaço livre no disco do cache (usado pelo timer de 30 s da interface).
#[tauri::command]
fn get_free_space() -> Result<Option<u64>, String> {
    let base_dir = resolve_base_dir()?;
    let config_path = base_dir.join("config.json");
    let config = match load_config(&config_path) {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };
    Ok(free_space_bytes(Path::new(&config.cache_root)))
}

/// Cancela apenas a cópia em andamento; não interrompe um jogo já em execução.
#[tauri::command]
fn cancel_play(state: tauri::State<'_, PlayState>) -> Result<bool, String> {
    if !state.staging.load(Ordering::SeqCst) {
        return Ok(false);
    }
    let cancel = state
        .cancel
        .lock()
        .map_err(|_| "Erro interno ao acessar cancelamento.".to_string())?;
    cancel.store(true, Ordering::SeqCst);
    Ok(true)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(PlayState::default())
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let state = window.state::<PlayState>();
                if state.running.load(Ordering::SeqCst) && !state.allow_close.load(Ordering::SeqCst)
                {
                    api.prevent_close();
                    let app_handle = window.app_handle().clone();
                    let win = window.clone();
                    let allow_close = Arc::clone(&state.allow_close);
                    app_handle
                        .dialog()
                        .message("O jogo está em execução. Se fechar o launcher agora, os saves não serão enviados para a nuvem quando você sair do jogo; eles ficam pendentes e são enviados na próxima vez que abrir o launcher.")
                        .title("Jogo em execução")
                        .kind(MessageDialogKind::Warning)
                        .buttons(MessageDialogButtons::OkCancelCustom(
                            "Fechar mesmo assim".to_string(),
                            "Continuar aberto".to_string(),
                        ))
                        .show(move |confirmed| {
                            if confirmed {
                                allow_close.store(true, Ordering::SeqCst);
                                let _ = win.close();
                            }
                        });
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            list_games,
            get_config,
            save_config_cmd,
            scan_library_cmd,
            remove_from_cache,
            play_game,
            preload_game_cmd,
            upload_new_game_cmd,
            cancel_transfer,
            recover_on_startup,
            get_free_space,
            cancel_play
        ])
        .run(tauri::generate_context!())
        .expect("erro ao iniciar aplicação Tauri");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_config_timeout_returns_friendly_error_on_slow_validation() {
        let mut cfg_path = std::env::temp_dir();
        cfg_path.push(format!(
            "cloudstage_app_timeout_{}_{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        let dto = ConfigDto {
            library_root: "T:\\Jogos".to_string(),
            cache_root: "C:\\CloudStageCache".to_string(),
            threads: 4,
            policy_mode: "limit_gb".to_string(),
            policy_value: 80,
            auto_upload_new: false,
        };

        let err = save_config_with_validator_timeout(
            cfg_path.clone(),
            dto,
            Duration::from_millis(50),
            |_cfg| {
                std::thread::sleep(Duration::from_millis(250));
                Ok(())
            },
        )
        .unwrap_err();

        assert_eq!(err, "A unidade demorou a responder. Tente de novo.");
        assert!(!cfg_path.exists());
    }

    #[test]
    fn second_transfer_refused_while_first_is_running() {
        let slot: Arc<Mutex<Option<ActiveTransfer>>> = Arc::new(Mutex::new(None));
        let cancel1 = Arc::new(AtomicBool::new(false));
        let guard1 = try_begin_transfer(
            &slot,
            "jogo-a",
            "JogoA",
            "Jogo A",
            TransferKind::Preload,
            cancel1,
        )
        .unwrap();

        let cancel2 = Arc::new(AtomicBool::new(false));
        let err = try_begin_transfer(
            &slot,
            "jogo-b",
            "JogoB",
            "Jogo B",
            TransferKind::Upload,
            cancel2,
        )
        .err()
        .expect("segunda transferência deveria ser recusada");
        assert_eq!(err, "Já existe uma transferência em andamento: Jogo A");

        drop(guard1);
        let cancel3 = Arc::new(AtomicBool::new(false));
        assert!(try_begin_transfer(
            &slot,
            "jogo-b",
            "JogoB",
            "Jogo B",
            TransferKind::Upload,
            cancel3,
        )
        .is_ok());
    }

    fn snap(size: u64, files: u64) -> FolderSnapshot {
        FolderSnapshot { size_bytes: size, file_count: files }
    }

    #[test]
    fn stability_unknown_without_two_measurements() {
        let mut e = StabilityEntry { last: None, state: StabilityState::Unknown };
        // primeira medição -> ainda desconhecido (precisa de duas medições)
        assert_eq!(apply_measurement(&mut e, snap(100, 2)), StabilityState::Unknown);
        assert_eq!(stability_label(e.state), "unknown");
    }

    #[test]
    fn stability_stable_when_two_measurements_are_equal() {
        let mut e = StabilityEntry { last: Some(snap(100, 2)), state: StabilityState::Unknown };
        assert_eq!(apply_measurement(&mut e, snap(100, 2)), StabilityState::Stable);
        assert_eq!(stability_label(e.state), "stable");
    }

    #[test]
    fn stability_unstable_when_measurements_differ() {
        // diferença no tamanho total
        let mut e = StabilityEntry { last: Some(snap(100, 2)), state: StabilityState::Unknown };
        assert_eq!(apply_measurement(&mut e, snap(120, 2)), StabilityState::Unstable);
        assert_eq!(stability_label(e.state), "unstable");
        // diferença só no número de arquivos
        let mut e2 = StabilityEntry { last: Some(snap(100, 2)), state: StabilityState::Unknown };
        assert_eq!(apply_measurement(&mut e2, snap(100, 3)), StabilityState::Unstable);
    }

    #[test]
    fn stability_timeout_returns_unknown() {
        // mesmo estando instável, timeout resulta em desconhecido (nunca bloqueia)
        let mut e = StabilityEntry { last: Some(snap(100, 2)), state: StabilityState::Unstable };
        assert_eq!(apply_stability(&mut e, None), StabilityState::Unknown);
        assert_eq!(stability_label(e.state), "unknown");
    }

    #[test]
    fn local_cache_statuses_are_treated_as_stable() {
        for s in ["ready", "uploading", "local_only", "new_ssd"] {
            assert!(is_local_cache_status(s), "{s} deveria ser local");
        }
        for s in ["cloud", "staging"] {
            assert!(!is_local_cache_status(s), "{s} não deveria ser local");
        }
    }

    #[test]
    fn card_stability_derivation() {
        // Jogo local (no SSD) -> selo normal ("stable")
        let stability_local = if is_local_cache_status("ready") {
            "stable".to_string()
        } else {
            "unknown".to_string()
        };
        assert_eq!(stability_local, "stable");
        // Jogo na nuvem recém-semeado (1 medição) -> "unknown" (selo cinza "Verificando...")
        let mut e = StabilityEntry { last: Some(snap(1, 1)), state: StabilityState::Unknown };
        assert_eq!(stability_label(e.state), "unknown");
        // Duas medições iguais -> "stable" (libera Jogar)
        apply_measurement(&mut e, snap(1, 1));
        assert_eq!(stability_label(e.state), "stable");
    }
}
