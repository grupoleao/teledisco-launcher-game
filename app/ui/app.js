const BYTES_PER_MB = 1024 * 1024;
const BYTES_PER_GB = 1024 * 1024 * 1024;

let allGames = [];
let activeFilter = "all";
let isPlaying = false;
let runningGameId = null;
let activePlayGameId = null;
let isScanning = false;
let firstConfigPrompted = false;
let currentPolicyMode = "limit_gb";
let autoUploadNew = false;
let lastBytesDone = 0;
let lastBytesTime = 0;
let lastProgressPayload = null;
let stallTimerId = null;
const saveSyncByGame = new Map();
const saveDoneTimers = new Map();
const cardTransfers = new Map();

function formatGb(bytes) {
  return `${(bytes / BYTES_PER_GB).toFixed(2)} GB`;
}

function formatMb(bytes) {
  return `${(bytes / BYTES_PER_MB).toFixed(1)} MB`;
}

function formatPlaytime(secs) {
  if (!secs || secs <= 0) {
    return "0min";
  }
  if (secs < 60) {
    return `${secs}s`;
  }
  if (secs < 3600) {
    return `${Math.floor(secs / 60)}min`;
  }
  const h = Math.floor(secs / 3600);
  const m = Math.floor((secs % 3600) / 60);
  return m > 0 ? `${h}h ${m}min` : `${h}h`;
}

function formatEta(etaSecs) {
  if (etaSecs == null || !Number.isFinite(etaSecs) || etaSecs < 0) {
    return "calculando...";
  }
  const s = Math.ceil(etaSecs);
  if (s < 60) {
    return `${s}s`;
  }
  const mins = Math.floor(s / 60);
  const rem = s % 60;
  return `${mins}m ${rem}s`;
}

function showBanner(text, isError = false) {
  const banner = document.getElementById("status-banner");
  if (!text) {
    banner.textContent = "";
    banner.className = "banner hidden";
    return;
  }
  banner.textContent = text;
  banner.className = isError ? "banner error" : "banner";
}

function updateCount(shown, total) {
  const badge = document.getElementById("game-count");
  if (shown === total) {
    badge.textContent = total === 1 ? "1 jogo" : `${total} jogos`;
  } else {
    badge.textContent = `${shown} de ${total} jogos`;
  }
}

function renderCacheSummary(summary) {
  const el = document.getElementById("cache-summary");
  if (!summary) {
    el.textContent = "Cache SSD: não configurado";
    return;
  }
  const used = formatGb(summary.used_bytes);
  const cap = summary.policy_mode === "limit_gb" && summary.limit_gb != null
    ? ` / ${summary.limit_gb} GB`
    : "";
  const free = summary.free_bytes != null
    ? ` • Livre no disco: ${formatGb(summary.free_bytes)}`
    : "";
  el.textContent = `Cache SSD: ${used}${cap}${free}`;
}

function setPlayButtonsDisabled(disabled) {
  isPlaying = disabled;
  for (const btn of document.querySelectorAll("#games-grid .btn-play")) {
    const gid = btn.dataset.gameId;
    const game = allGames.find((g) => g.id === gid);
    const waitingUpload = game && game.cache_status !== "ready" && !game.is_stable;
    const isThisRunning = runningGameId && gid === runningGameId;
    const otherRunning = Boolean(runningGameId && gid !== runningGameId);

    btn.disabled = disabled || waitingUpload || otherRunning || btn.dataset.hasExe !== "1";
    if (isThisRunning) {
      btn.textContent = "Em execução";
      btn.title = "";
    } else if (otherRunning) {
      btn.textContent = "Jogar";
      btn.title = "Feche o jogo em execução";
    } else if (waitingUpload) {
      btn.textContent = "Aguardando upload";
      btn.title = "";
    } else {
      btn.textContent = "Jogar";
      btn.title = "";
    }
  }
  for (const btn of document.querySelectorAll("#games-grid .btn-remove")) {
    btn.disabled = disabled;
  }
}

function setPlayBar(phase, message) {
  const bar = document.getElementById("play-bar");
  const statusText = document.getElementById("play-status-text");
  const fileText = document.getElementById("play-file-text");
  const progressWrapper = document.getElementById("progress-wrapper");
  const cancelBtn = document.getElementById("cancel-play-btn");

  bar.classList.remove("hidden", "error");
  statusText.textContent = message;

  if (phase === "staging") {
    progressWrapper.classList.remove("hidden");
    cancelBtn.classList.remove("hidden");
    cancelBtn.disabled = false;
  } else if (phase === "running") {
    progressWrapper.classList.add("hidden");
    cancelBtn.classList.add("hidden");
    fileText.textContent = "";
  } else if (phase === "error") {
    bar.classList.add("error");
    progressWrapper.classList.add("hidden");
    cancelBtn.classList.add("hidden");
    fileText.textContent = "";
  } else {
    progressWrapper.classList.add("hidden");
    cancelBtn.classList.add("hidden");
    fileText.textContent = "";
  }
}

function renderProgressDetails(p) {
  const detailsEl = document.getElementById("progress-details");
  const filesDone = Number(p.files_done || 0);
  const filesTotal = Number(p.files_total || 0);
  const activeCount = Array.isArray(p.active_files) ? p.active_files.length : 0;
  const stalled = Date.now() - lastBytesTime >= 5000 && p.bytes_done < p.bytes_total;

  const baseInfo =
    `${formatMb(p.bytes_done)} / ${formatMb(p.bytes_total)} • Arquivos: ${filesDone} de ${filesTotal} • ${Number(p.mb_per_s || 0).toFixed(1)} MB/s`;

  detailsEl.innerHTML = "";
  const textSpan = document.createElement("span");
  textSpan.textContent = `${baseInfo} • `;
  detailsEl.appendChild(textSpan);

  if (stalled) {
    const dot = document.createElement("span");
    dot.className = "blink-dot";
    const waitSpan = document.createElement("span");
    waitSpan.textContent = `Aguardando a nuvem (${activeCount} arquivos em leitura)...`;
    detailsEl.appendChild(dot);
    detailsEl.appendChild(waitSpan);
  } else {
    const etaSpan = document.createElement("span");
    etaSpan.textContent = `Restante: ${formatEta(p.eta_secs)}`;
    detailsEl.appendChild(etaSpan);
  }
}

function updateProgressUI(p) {
  const pct = Math.max(0, Math.min(100, Number(p.percent) || 0));
  if (p.bytes_done !== lastBytesDone) {
    lastBytesDone = p.bytes_done;
    lastBytesTime = Date.now();
  }
  lastProgressPayload = p;
  document.getElementById("progress-fill").style.width = `${pct.toFixed(1)}%`;
  document.getElementById("play-status-text").textContent = `Copiando (${pct.toFixed(1)}%)`;
  document.getElementById("play-file-text").textContent = p.current_file || "";
  renderProgressDetails(p);
}

async function startPlay(game) {
  const invoke = window.__TAURI__?.core?.invoke;
  if (!invoke || isPlaying) {
    return;
  }

  activePlayGameId = game.id;
  setPlayButtonsDisabled(true);
  lastBytesDone = -1;
  lastBytesTime = Date.now();
  lastProgressPayload = null;
  if (stallTimerId) {
    clearInterval(stallTimerId);
  }
  stallTimerId = setInterval(() => {
    if (lastProgressPayload && isPlaying) {
      renderProgressDetails(lastProgressPayload);
    }
  }, 1000);

  document.getElementById("progress-fill").style.width = "0%";
  document.getElementById("progress-details").textContent = "Iniciando...";
  document.getElementById("play-file-text").textContent = "";
  setPlayBar("staging", "Preparando arquivos do jogo...");

  try {
    await invoke("play_game", { id: game.id, folder: game.folder || null });
  } catch (err) {
    if (stallTimerId) {
      clearInterval(stallTimerId);
      stallTimerId = null;
    }
    activePlayGameId = null;
    setPlayBar("error", String(err));
    setPlayButtonsDisabled(false);
  }
}

async function preloadGame(game) {
  const invoke = window.__TAURI__?.core?.invoke;
  if (!invoke) {
    return;
  }
  try {
    cardTransfers.set(game.id, {
      kind: "preload",
      percent: 0,
      filesDone: 0,
      filesTotal: 0,
      mbPerS: 0,
    });
    updateGameCard(game.id);
    await invoke("preload_game_cmd", { id: game.id });
  } catch (err) {
    cardTransfers.delete(game.id);
    updateGameCard(game.id);
    showBanner(String(err), true);
  }
}

async function uploadNewGame(game) {
  const invoke = window.__TAURI__?.core?.invoke;
  if (!invoke) {
    return;
  }
  try {
    cardTransfers.set(game.id, {
      kind: "upload",
      percent: 0,
      filesDone: 0,
      filesTotal: 0,
      mbPerS: 0,
    });
    game.cache_status = "uploading";
    updateGameCard(game.id);
    await invoke("upload_new_game_cmd", { id: game.id, folder: game.folder });
  } catch (err) {
    cardTransfers.delete(game.id);
    updateGameCard(game.id);
    showBanner(String(err), true);
  }
}

async function cancelCardTransfer(gameId) {
  const invoke = window.__TAURI__?.core?.invoke;
  if (!invoke) {
    return;
  }
  try {
    await invoke("cancel_transfer", { id: gameId });
  } catch (_) {}
}

async function cancelPlay() {
  const invoke = window.__TAURI__?.core?.invoke;
  if (!invoke) {
    return;
  }
  const cancelBtn = document.getElementById("cancel-play-btn");
  cancelBtn.disabled = true;
  try {
    await invoke("cancel_play");
  } catch (_) {
    cancelBtn.disabled = false;
  }
}

async function removeFromCache(game) {
  const invoke = window.__TAURI__?.core?.invoke;
  if (!invoke) {
    return;
  }
  const notInCloud =
    game.cache_status === "new_ssd" ||
    game.cache_status === "uploading" ||
    game.cache_status === "local_only";

  const msg = notInCloud
    ? `Remover "${game.title}" do SSD? Atenção: este jogo ainda não está na nuvem e será apagado permanentemente.`
    : `Remover "${game.title}" do cache SSD? Os arquivos na nuvem não serão apagados.`;

  const askConfirm = window.__TAURI__?.dialog?.confirm;
  const confirmed = askConfirm
    ? await askConfirm(msg, { title: "Remover do SSD", kind: "warning" })
    : window.confirm(msg);

  if (!confirmed) {
    return;
  }

  try {
    await invoke("remove_from_cache", {
      id: game.id,
      folder: game.folder || null,
      force: notInCloud,
    });
    showBanner(`"${game.title}" removido do SSD.`);
    await loadGames();
  } catch (err) {
    showBanner(String(err), true);
  }
}

function statusPillInfo(cacheStatus) {
  if (cacheStatus === "ready") {
    return { label: "Pronto no SSD", cls: "ready" };
  }
  if (cacheStatus === "staging") {
    return { label: "Transferindo", cls: "staging" };
  }
  if (cacheStatus === "new_ssd") {
    return { label: "Novo no SSD", cls: "new_ssd" };
  }
  if (cacheStatus === "uploading") {
    return { label: "Enviando...", cls: "uploading" };
  }
  if (cacheStatus === "local_only") {
    return { label: "Só no SSD", cls: "local_only" };
  }
  return { label: "Na Nuvem", cls: "cloud" };
}

function matchesFilter(game, filter, query) {
  if (filter === "ssd" && game.cache_status === "cloud") {
    return false;
  }
  if (filter === "cloud" && game.cache_status !== "cloud") {
    return false;
  }
  if (query && !game.title.toLowerCase().includes(query)) {
    return false;
  }
  return true;
}

function buildCardElement(game) {
  const card = document.createElement("article");
  card.className = "card";
  card.dataset.gameId = game.id;

  const info = document.createElement("div");

  const top = document.createElement("div");
  top.className = "card-top";

  const title = document.createElement("h2");
  title.className = "card-title";
  title.textContent = game.title;

  const pills = document.createElement("div");
  pills.className = "card-pills";

  const isThisRunning = runningGameId === game.id || game.is_running;
  const waitingUpload = game.cache_status !== "ready" && !game.is_stable;
  const syncState = saveSyncByGame.get(game.id);

  if (isThisRunning) {
    const runPill = document.createElement("span");
    runPill.className = "status-pill running";
    const dot = document.createElement("span");
    dot.className = "blink-dot green";
    const txt = document.createElement("span");
    txt.textContent = "Em execução";
    runPill.appendChild(dot);
    runPill.appendChild(txt);
    pills.appendChild(runPill);
  } else {
    const pillInfo = statusPillInfo(game.cache_status);
    const pill = document.createElement("span");
    pill.className = `status-pill ${pillInfo.cls}`;
    pill.textContent = pillInfo.label;
    pills.appendChild(pill);
  }

  if (!isThisRunning && waitingUpload) {
    const uploadPill = document.createElement("span");
    uploadPill.className = "status-pill cloud-uploading";
    const dot = document.createElement("span");
    dot.className = "blink-dot";
    const txt = document.createElement("span");
    txt.textContent = "Enviando para a nuvem...";
    uploadPill.appendChild(dot);
    uploadPill.appendChild(txt);
    pills.appendChild(uploadPill);
  }

  if (syncState?.phase === "done") {
    const donePill = document.createElement("span");
    donePill.className = "status-pill saves-done";
    donePill.textContent = "Saves enviados";
    pills.appendChild(donePill);
  }

  top.appendChild(title);
  top.appendChild(pills);

  const meta = document.createElement("div");
  meta.className = "card-meta";

  const size = document.createElement("span");
  size.textContent = `Tamanho: ${formatGb(game.size_bytes)}`;

  const playtime = document.createElement("span");
  playtime.textContent = `Tempo jogado: ${formatPlaytime(game.playtime_secs)}`;

  const exe = document.createElement("span");
  if (game.exe) {
    exe.className = "card-exe";
    exe.textContent = game.exe;
  } else {
    exe.className = "card-exe missing";
    exe.textContent = "sem executável";
  }

  meta.appendChild(size);
  meta.appendChild(playtime);
  meta.appendChild(exe);
  info.appendChild(top);
  info.appendChild(meta);

  if (game.cache_status !== "new_ssd" && game.cache_status !== "uploading" && game.cache_status !== "local_only") {
    const savesBox = document.createElement("div");
    savesBox.className = "card-saves";

    const savesHeader = document.createElement("div");
    savesHeader.className = "card-saves-header";

    const autoDirs = Array.isArray(game.auto_save_dirs) ? game.auto_save_dirs : [];
    const userPaths = Array.isArray(game.user_save_paths) ? game.user_save_paths : [];
    const allLabels = [...autoDirs, ...userPaths];

    const savesLabel = document.createElement("span");
    if (allLabels.length === 0) {
      savesLabel.className = "saves-unconfigured";
      savesLabel.textContent = "Saves: não configurado";
    } else {
      savesLabel.textContent = `Saves: ${allLabels.join(", ")}`;
    }

    const addSaveBtn = document.createElement("button");
    addSaveBtn.type = "button";
    addSaveBtn.className = "btn-xs";
    addSaveBtn.textContent = "Adicionar pasta";
    addSaveBtn.addEventListener("click", () => addSavePath(game));

    savesHeader.appendChild(savesLabel);
    savesHeader.appendChild(addSaveBtn);
    savesBox.appendChild(savesHeader);

    if (userPaths.length > 0) {
      const list = document.createElement("div");
      list.className = "card-saves-list";
      for (const sp of userPaths) {
        const row = document.createElement("div");
        row.className = "save-path-item";

        const pathSpan = document.createElement("span");
        pathSpan.className = "save-path-text";
        pathSpan.textContent = sp;
        pathSpan.title = sp;

        const rmBtn = document.createElement("button");
        rmBtn.type = "button";
        rmBtn.className = "btn-xs danger";
        rmBtn.textContent = "Remover";
        rmBtn.addEventListener("click", () => removeSavePath(game, sp));

        row.appendChild(pathSpan);
        row.appendChild(rmBtn);
        list.appendChild(row);
      }
      savesBox.appendChild(list);
    }

    info.appendChild(savesBox);
  }

  if (syncState?.phase === "syncing") {
    const syncBox = document.createElement("div");
    syncBox.className = "card-save-sync";

    const header = document.createElement("div");
    header.className = "card-save-sync-header";

    const label = document.createElement("span");
    label.className = "card-save-sync-label";
    const dot = document.createElement("span");
    dot.className = "blink-dot";
    const txt = document.createElement("span");
    txt.textContent = "Enviando saves...";
    label.appendChild(dot);
    label.appendChild(txt);

    const filesDone = Number(syncState.filesDone || 0);
    const filesTotal = Number(syncState.filesTotal || 0);
    const countSpan = document.createElement("span");
    countSpan.textContent = `arquivos ${filesDone} de ${filesTotal}`;

    header.appendChild(label);
    header.appendChild(countSpan);

    const track = document.createElement("div");
    track.className = "card-save-track";
    const fill = document.createElement("div");
    fill.className = "card-save-fill";
    const pct = filesTotal > 0 ? Math.min(100, (filesDone / filesTotal) * 100) : 45;
    fill.style.width = `${pct.toFixed(0)}%`;
    track.appendChild(fill);

    syncBox.appendChild(header);
    syncBox.appendChild(track);
    info.appendChild(syncBox);
  }

  const cardTransfer = cardTransfers.get(game.id);
  if (cardTransfer) {
    const trBox = document.createElement("div");
    trBox.className = "card-save-sync";

    const header = document.createElement("div");
    header.className = "card-save-sync-header";

    const label = document.createElement("span");
    label.className = "card-save-sync-label";
    label.textContent = cardTransfer.kind === "upload" ? "Enviando..." : "Pré-carregando...";

    const filesDone = Number(cardTransfer.filesDone || 0);
    const filesTotal = Number(cardTransfer.filesTotal || 0);
    const speed = Number(cardTransfer.mbPerS || 0).toFixed(1);
    const countSpan = document.createElement("span");
    countSpan.textContent = `arquivos ${filesDone} de ${filesTotal} • ${speed} MB/s`;

    header.appendChild(label);
    header.appendChild(countSpan);

    const track = document.createElement("div");
    track.className = "card-save-track";
    const fill = document.createElement("div");
    fill.className = "card-save-fill";
    const pct = Math.max(0, Math.min(100, Number(cardTransfer.percent) || 0));
    fill.style.width = `${pct.toFixed(1)}%`;
    track.appendChild(fill);

    trBox.appendChild(header);
    trBox.appendChild(track);
    info.appendChild(trBox);
  }

  const actions = document.createElement("div");
  actions.className = "card-actions";

  const playBtn = document.createElement("button");
  playBtn.type = "button";
  playBtn.className = "btn-play";
  playBtn.dataset.gameId = game.id;
  playBtn.dataset.hasExe = game.exe ? "1" : "0";

  const otherRunning = Boolean(runningGameId && runningGameId !== game.id);
  if (isThisRunning) {
    playBtn.textContent = "Em execução";
    playBtn.disabled = true;
  } else if (otherRunning) {
    playBtn.textContent = "Jogar";
    playBtn.disabled = true;
    playBtn.title = "Feche o jogo em execução";
  } else if (waitingUpload) {
    playBtn.textContent = "Aguardando upload";
    playBtn.disabled = true;
  } else {
    playBtn.textContent = "Jogar";
    playBtn.disabled = isPlaying || !game.exe;
  }
  playBtn.addEventListener("click", () => startPlay(game));
  actions.appendChild(playBtn);

  if (cardTransfer) {
    const cancelTrBtn = document.createElement("button");
    cancelTrBtn.type = "button";
    cancelTrBtn.className = "btn-cancel-sm";
    cancelTrBtn.textContent = "Cancelar";
    cancelTrBtn.addEventListener("click", () => cancelCardTransfer(game.id));
    actions.appendChild(cancelTrBtn);
  } else if (game.cache_status === "new_ssd" || game.cache_status === "local_only") {
    const uploadBtn = document.createElement("button");
    uploadBtn.type = "button";
    uploadBtn.className = "btn-secondary";
    uploadBtn.textContent = "Enviar para a nuvem";
    uploadBtn.disabled = isThisRunning;
    uploadBtn.addEventListener("click", () => uploadNewGame(game));
    actions.appendChild(uploadBtn);
  } else if (game.cache_status === "cloud") {
    const preloadBtn = document.createElement("button");
    preloadBtn.type = "button";
    preloadBtn.className = "btn-secondary";
    preloadBtn.textContent = "Pré-carregar no SSD";
    if (currentPolicyMode === "none") {
      preloadBtn.disabled = true;
      preloadBtn.title =
        "No modo sem cache o jogo seria apagado em seguida; mude a política nas Configurações";
    } else {
      preloadBtn.disabled = isPlaying || waitingUpload;
    }
    preloadBtn.addEventListener("click", () => preloadGame(game));
    actions.appendChild(preloadBtn);
  }

  if (game.cache_status !== "cloud") {
    const removeBtn = document.createElement("button");
    removeBtn.type = "button";
    removeBtn.className = "btn-remove";
    removeBtn.textContent = "Remover do SSD";
    removeBtn.disabled = isPlaying || isThisRunning || Boolean(cardTransfer);
    removeBtn.addEventListener("click", () => removeFromCache(game));
    actions.appendChild(removeBtn);
  }

  card.appendChild(info);
  card.appendChild(actions);
  return card;
}

function updateGameCard(gameId) {
  const game = allGames.find((g) => g.id === gameId);
  const grid = document.getElementById("games-grid");
  if (!game || !grid) {
    return;
  }
  const existing = grid.querySelector(`.card[data-game-id="${CSS.escape(gameId)}"]`);
  if (existing) {
    existing.replaceWith(buildCardElement(game));
  }
}

function renderGames() {
  const grid = document.getElementById("games-grid");
  const filterText = document.getElementById("search-input").value;
  const query = filterText.trim().toLowerCase();

  const filtered = allGames.filter((g) => matchesFilter(g, activeFilter, query));
  updateCount(filtered.length, allGames.length);
  grid.innerHTML = "";

  if (allGames.length > 0 && filtered.length === 0) {
    showBanner("Nenhum jogo corresponde ao filtro atual.");
    return;
  }

  for (const game of filtered) {
    grid.appendChild(buildCardElement(game));
  }
}

async function loadGames(preserveBanner = false) {
  const invoke = window.__TAURI__?.core?.invoke;
  if (!invoke) {
    showBanner("API do Tauri indisponível.", true);
    return;
  }

  try {
    const res = await invoke("list_games");
    allGames = Array.isArray(res.games) ? res.games : [];
    runningGameId = res.running_game_id || null;
    currentPolicyMode = res.policy_mode || "limit_gb";
    autoUploadNew = Boolean(res.auto_upload_new);
    if (runningGameId) {
      isPlaying = true;
    }
    renderCacheSummary(res.cache_summary);

    if (!preserveBanner) {
      showBanner(res.message || "");
    }

    renderGames();
    maybeStartNextAutoUpload();

    if (!res.config_found && !firstConfigPrompted) {
      firstConfigPrompted = true;
      await openSettings();
    }
  } catch (err) {
    allGames = [];
    updateCount(0, 0);
    showBanner(`Erro ao carregar biblioteca: ${err}`, true);
  }
}

async function recoverOnStartup() {
  const invoke = window.__TAURI__?.core?.invoke;
  if (!invoke) {
    return false;
  }
  try {
    const rep = await invoke("recover_on_startup");
    const lines = [];
    if (Array.isArray(rep?.synced_games)) {
      for (const [, title] of rep.synced_games) {
        lines.push(`Saves de ${title} enviados para a nuvem`);
      }
    }
    if (Array.isArray(rep?.errors) && rep.errors.length > 0) {
      lines.push(`Erros na recuperação: ${rep.errors.join(" | ")}`);
    }
    if (lines.length > 0) {
      showBanner(lines.join("\n"), Boolean(rep?.errors?.length));
      return true;
    }
  } catch (err) {
    showBanner(`Erro na recuperação ao iniciar: ${err}`, true);
    return true;
  }
  return false;
}

function syncPolicyValueVisibility() {
  const mode = document.getElementById("cfg-policy-mode").value;
  const field = document.getElementById("cfg-policy-value-field");
  const label = document.getElementById("cfg-policy-value-label");
  const input = document.getElementById("cfg-policy-value");

  if (mode === "none") {
    field.classList.add("hidden");
  } else {
    field.classList.remove("hidden");
    if (mode === "keep_last") {
      label.textContent = "Quantidade de jogos";
      if (!input.value || Number(input.value) <= 0) {
        input.value = "3";
      }
    } else {
      label.textContent = "Limite (GB)";
      if (!input.value || Number(input.value) <= 0) {
        input.value = "80";
      }
    }
  }
}

async function openSettings() {
  const invoke = window.__TAURI__?.core?.invoke;
  const modal = document.getElementById("settings-modal");
  const errBox = document.getElementById("settings-error");
  errBox.classList.add("hidden");
  errBox.textContent = "";

  if (invoke) {
    try {
      const cfg = await invoke("get_config");
      if (cfg) {
        document.getElementById("cfg-library-root").value = cfg.library_root || "";
        document.getElementById("cfg-cache-root").value = cfg.cache_root || "";
        document.getElementById("cfg-threads").value = String(cfg.threads || 8);
        document.getElementById("cfg-policy-mode").value = cfg.policy_mode || "limit_gb";
        document.getElementById("cfg-policy-value").value = String(cfg.policy_value || 80);
        document.getElementById("cfg-auto-upload-new").checked = Boolean(cfg.auto_upload_new);
      } else {
        document.getElementById("cfg-threads").value = "8";
        document.getElementById("cfg-policy-mode").value = "limit_gb";
        document.getElementById("cfg-policy-value").value = "80";
        document.getElementById("cfg-auto-upload-new").checked = false;
      }
    } catch (err) {
      errBox.textContent = String(err);
      errBox.classList.remove("hidden");
    }
  }

  syncPolicyValueVisibility();
  modal.classList.remove("hidden");
}

function closeSettings() {
  document.getElementById("settings-modal").classList.add("hidden");
}

async function pickFolder(targetInputId) {
  const openDialog = window.__TAURI__?.dialog?.open;
  if (!openDialog) {
    return;
  }
  const selected = await openDialog({ directory: true, multiple: false });
  if (typeof selected === "string" && selected) {
    document.getElementById(targetInputId).value = selected;
  }
}

async function saveSettings(event) {
  event.preventDefault();
  const invoke = window.__TAURI__?.core?.invoke;
  if (!invoke) {
    return;
  }

  const errBox = document.getElementById("settings-error");
  const saveBtn = document.getElementById("save-settings-btn");
  errBox.classList.add("hidden");
  errBox.textContent = "";

  const payload = {
    library_root: document.getElementById("cfg-library-root").value,
    cache_root: document.getElementById("cfg-cache-root").value,
    threads: Number(document.getElementById("cfg-threads").value) || 0,
    policy_mode: document.getElementById("cfg-policy-mode").value,
    policy_value: Number(document.getElementById("cfg-policy-value").value) || 0,
    auto_upload_new: document.getElementById("cfg-auto-upload-new").checked,
  };

  saveBtn.disabled = true;
  saveBtn.textContent = "Salvando...";
  try {
    const effectiveCache = await invoke("save_config_cmd", { cfg: payload });
    if (effectiveCache) {
      document.getElementById("cfg-cache-root").value = effectiveCache;
    }
    closeSettings();
    showBanner(
      effectiveCache
        ? `Configurações salvas (cache em: ${effectiveCache}).`
        : "Configurações salvas."
    );
    await loadGames(true);
  } catch (err) {
    errBox.textContent = String(err);
    errBox.classList.remove("hidden");
  } finally {
    saveBtn.disabled = false;
    saveBtn.textContent = "Salvar";
  }
}

async function scanLibrary() {
  const invoke = window.__TAURI__?.core?.invoke;
  if (!invoke || isScanning) {
    return;
  }

  const btn = document.getElementById("scan-btn");
  isScanning = true;
  btn.disabled = true;
  btn.textContent = "Varrendo...";

  try {
    const res = await invoke("scan_library_cmd");
    const lines = [`Varredura concluída: ${res.game_count} jogo(s) encontrado(s).`];
    if (res.warnings?.length) {
      lines.push(`Avisos (${res.warnings.length}): ${res.warnings.join(" | ")}`);
    }
    if (res.errors?.length) {
      lines.push(`Erros (${res.errors.length}): ${res.errors.join(" | ")}`);
    }
    showBanner(lines.join("\n"), Boolean(res.errors?.length));
    await loadGames(true);
  } catch (err) {
    showBanner(`Erro ao atualizar biblioteca: ${err}`, true);
  } finally {
    isScanning = false;
    btn.disabled = false;
    btn.textContent = "Atualizar Biblioteca";
  }
}

let currentDiscovery = null;

async function addSavePath(game) {
  const invoke = window.__TAURI__?.core?.invoke;
  const openDialog = window.__TAURI__?.dialog?.open;
  if (!invoke || !openDialog) {
    return;
  }
  const selected = await openDialog({ directory: true, multiple: false });
  if (typeof selected !== "string" || !selected) {
    return;
  }
  try {
    const res = await invoke("add_game_save_path", { id: game.id, path: selected });
    game.auto_save_dirs = res.auto_save_dirs || [];
    game.user_save_paths = res.user_save_paths || [];
    updateGameCard(game.id);
  } catch (err) {
    showBanner(String(err), true);
  }
}

async function removeSavePath(game, path) {
  const invoke = window.__TAURI__?.core?.invoke;
  if (!invoke) {
    return;
  }
  try {
    const res = await invoke("remove_game_save_path", { id: game.id, path });
    game.auto_save_dirs = res.auto_save_dirs || [];
    game.user_save_paths = res.user_save_paths || [];
    updateGameCard(game.id);
  } catch (err) {
    showBanner(String(err), true);
  }
}

function openSaveDiscoveryModal(payload) {
  currentDiscovery = payload;
  const modal = document.getElementById("save-discovery-modal");
  const subtitle = document.getElementById("discovery-subtitle");
  const list = document.getElementById("discovery-list");
  const skipBox = document.getElementById("discovery-skip-future");
  const errBox = document.getElementById("discovery-error");

  subtitle.textContent = `Estes arquivos mudaram durante o jogo "${payload.game_title}". Quer sincronizar algum como save?`;
  skipBox.checked = false;
  errBox.classList.add("hidden");
  errBox.textContent = "";
  list.innerHTML = "";

  for (const cand of payload.candidates || []) {
    const label = document.createElement("label");
    label.className = "discovery-item";

    const left = document.createElement("div");
    left.className = "discovery-item-left";

    const cb = document.createElement("input");
    cb.type = "checkbox";
    cb.value = cand.path;

    const pathSpan = document.createElement("span");
    pathSpan.className = "discovery-path";
    pathSpan.textContent = cand.path;

    left.appendChild(cb);
    left.appendChild(pathSpan);

    const meta = document.createElement("span");
    meta.className = "discovery-meta";
    meta.textContent = `${formatMb(cand.size_bytes)} (${cand.file_count} arq.)`;

    label.appendChild(left);
    label.appendChild(meta);
    list.appendChild(label);
  }

  modal.classList.remove("hidden");
}

async function closeSaveDiscoveryModal(applySkip = true) {
  const invoke = window.__TAURI__?.core?.invoke;
  const modal = document.getElementById("save-discovery-modal");
  const skip = document.getElementById("discovery-skip-future").checked;
  if (applySkip && skip && invoke && currentDiscovery) {
    try {
      await invoke("apply_save_discovery", {
        id: currentDiscovery.game_id,
        paths: [],
        skipFuture: true,
      });
    } catch (_) {}
  }
  currentDiscovery = null;
  modal.classList.add("hidden");
}

async function submitSaveDiscovery() {
  const invoke = window.__TAURI__?.core?.invoke;
  if (!invoke || !currentDiscovery) {
    return;
  }
  const errBox = document.getElementById("discovery-error");
  errBox.classList.add("hidden");

  const checked = Array.from(
    document.querySelectorAll('#discovery-list input[type="checkbox"]:checked')
  ).map((el) => el.value);
  const skipFuture = document.getElementById("discovery-skip-future").checked;

  try {
    const res = await invoke("apply_save_discovery", {
      id: currentDiscovery.game_id,
      paths: checked,
      skipFuture,
    });
    const game = allGames.find((g) => g.id === currentDiscovery.game_id);
    if (game) {
      game.auto_save_dirs = res.auto_save_dirs || [];
      game.user_save_paths = res.user_save_paths || [];
      updateGameCard(game.id);
    }
    await closeSaveDiscoveryModal(false);
  } catch (err) {
    errBox.textContent = String(err);
    errBox.classList.remove("hidden");
  }
}

function maybeStartNextAutoUpload() {
  if (!autoUploadNew || isPlaying || cardTransfers.size > 0) {
    return;
  }
  const next = allGames.find(
    (g) => g.cache_status === "new_ssd" || g.cache_status === "local_only"
  );
  if (next) {
    uploadNewGame(next);
  }
}

function setupEvents() {
  const listen = window.__TAURI__?.event?.listen;
  if (!listen) {
    return;
  }

  listen("stage-progress", (event) => {
    if (event?.payload) {
      updateProgressUI(event.payload);
    }
  });

  listen("transfer-progress", (event) => {
    const p = event?.payload;
    if (!p) {
      return;
    }
    const key = p.orig_id && allGames.some((g) => g.id === p.orig_id) ? p.orig_id : p.id;
    cardTransfers.set(key, {
      kind: p.kind,
      percent: p.percent,
      filesDone: p.files_done,
      filesTotal: p.files_total,
      mbPerS: p.mb_per_s,
    });
    updateGameCard(key);
  });

  listen("transfer-finished", (event) => {
    const p = event?.payload;
    if (!p) {
      return;
    }
    const key = p.orig_id && allGames.some((g) => g.id === p.orig_id) ? p.orig_id : p.id;
    cardTransfers.delete(key);
    if (p.cache_summary) {
      renderCacheSummary(p.cache_summary);
    }
    const game = allGames.find((g) => g.id === key);
    if (game) {
      if (p.id && p.id !== game.id) {
        const oldId = game.id;
        game.id = p.id;
        const cardEl = document.querySelector(`.card[data-game-id="${CSS.escape(oldId)}"]`);
        if (cardEl) {
          cardEl.dataset.gameId = p.id;
        }
      }
      if (p.cache_status) {
        game.cache_status = p.cache_status;
      }
      if (p.ok) {
        game.is_stable = true;
      }
      updateGameCard(game.id);
    }
    if (p.message) {
      showBanner(p.message, !p.ok && !p.cancelled);
    }
    if (!p.cancelled) {
      maybeStartNextAutoUpload();
    }
  });

  listen("save-discovery-candidates", (event) => {
    const payload = event?.payload;
    if (payload && Array.isArray(payload.candidates) && payload.candidates.length > 0) {
      openSaveDiscoveryModal(payload);
    }
  });

  listen("stability-updated", (event) => {
    const updates = Array.isArray(event?.payload) ? event.payload : [];
    for (const u of updates) {
      const game = allGames.find((g) => g.id === u.id);
      if (game) {
        game.is_stable = Boolean(u.is_stable);
        if (typeof u.size_bytes === "number") {
          game.size_bytes = u.size_bytes;
        }
        updateGameCard(u.id);
      }
    }
  });

  listen("play-status", (event) => {
    const payload = event?.payload;
    if (!payload) {
      return;
    }
    const gid = payload.game_id || activePlayGameId;
    setPlayBar(payload.phase, payload.message);

    if (payload.phase === "running" || payload.phase === "syncing_saves" || payload.phase === "finished" || payload.phase === "error") {
      if (stallTimerId) {
        clearInterval(stallTimerId);
        stallTimerId = null;
      }
      lastProgressPayload = null;
    }

    if (payload.phase === "running") {
      runningGameId = gid || null;
      if (gid) {
        const g = allGames.find((item) => item.id === gid);
        if (g) {
          g.is_running = true;
        }
        updateGameCard(gid);
      }
      setPlayButtonsDisabled(true);
    } else if (payload.phase === "syncing_saves") {
      if (gid) {
        saveSyncByGame.set(gid, {
          phase: "syncing",
          filesDone: payload.files_done ?? 0,
          filesTotal: payload.files_total ?? 0,
        });
        updateGameCard(gid);
      }
    } else if (payload.phase === "finished") {
      const prevRunning = runningGameId || gid;
      runningGameId = null;
      activePlayGameId = null;
      if (payload.cache_summary) {
        renderCacheSummary(payload.cache_summary);
      }
      if (gid) {
        const game = allGames.find((item) => item.id === gid);
        if (game) {
          game.is_running = false;
          if (typeof payload.playtime_secs === "number") {
            game.playtime_secs = payload.playtime_secs;
          }
          if (payload.cache_status) {
            game.cache_status = payload.cache_status;
          }
        }
        if (payload.saves_synced) {
          saveSyncByGame.set(gid, { phase: "done" });
          const oldTimer = saveDoneTimers.get(gid);
          if (oldTimer) {
            clearTimeout(oldTimer);
          }
          const timerId = setTimeout(() => {
            saveSyncByGame.delete(gid);
            saveDoneTimers.delete(gid);
            updateGameCard(gid);
          }, 3000);
          saveDoneTimers.set(gid, timerId);
        } else {
          saveSyncByGame.delete(gid);
        }
        updateGameCard(gid);
      } else if (prevRunning) {
        updateGameCard(prevRunning);
      }
      setPlayButtonsDisabled(false);
    } else if (payload.phase === "error") {
      const prevRunning = runningGameId || gid;
      runningGameId = null;
      activePlayGameId = null;
      if (gid) {
        const game = allGames.find((item) => item.id === gid);
        if (game) {
          game.is_running = false;
        }
        saveSyncByGame.delete(gid);
        updateGameCard(gid);
      } else if (prevRunning) {
        updateGameCard(prevRunning);
      }
      setPlayButtonsDisabled(false);
    }
  });
}

document.addEventListener("DOMContentLoaded", async () => {
  document.getElementById("search-input").addEventListener("input", () => {
    showBanner("");
    renderGames();
  });

  for (const btn of document.querySelectorAll(".filter-btn")) {
    btn.addEventListener("click", () => {
      activeFilter = btn.dataset.filter || "all";
      for (const b of document.querySelectorAll(".filter-btn")) {
        b.classList.toggle("active", b === btn);
      }
      showBanner("");
      renderGames();
    });
  }

  document.getElementById("scan-btn").addEventListener("click", scanLibrary);
  document.getElementById("settings-btn").addEventListener("click", openSettings);
  document.getElementById("close-settings-btn").addEventListener("click", closeSettings);
  document.getElementById("cancel-settings-btn").addEventListener("click", closeSettings);
  document.getElementById("cfg-policy-mode").addEventListener("change", syncPolicyValueVisibility);
  document.getElementById("pick-library-btn").addEventListener("click", () => pickFolder("cfg-library-root"));
  document.getElementById("pick-cache-btn").addEventListener("click", () => pickFolder("cfg-cache-root"));
  document.getElementById("settings-form").addEventListener("submit", saveSettings);
  document.getElementById("cancel-play-btn").addEventListener("click", cancelPlay);
  document.getElementById("close-discovery-btn").addEventListener("click", () => closeSaveDiscoveryModal(true));
  document.getElementById("ignore-discovery-btn").addEventListener("click", () => closeSaveDiscoveryModal(true));
  document.getElementById("save-discovery-btn").addEventListener("click", submitSaveDiscovery);

  setupEvents();
  const showedRecoveryBanner = await recoverOnStartup();
  await loadGames(showedRecoveryBanner);
});
