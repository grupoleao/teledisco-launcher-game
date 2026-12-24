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
let copyFirstByteTime = null;
const saveSyncByGame = new Map();
const saveDoneTimers = new Map();
const gameSyncByGame = new Map();
const gameSyncDoneTimers = new Map();
const cardTransfers = new Map();
let lastCacheSummary = null;
let scanTimerId = null;
let scanDone = 0;
let scanTotal = 0;
let scanStartTime = 0;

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
  lastCacheSummary = summary || null;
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

function isLocalCache(status) {
  return (
    status === "ready" ||
    status === "uploading" ||
    status === "local_only" ||
    status === "new_ssd" ||
    status === "handed_off"
  );
}

async function refreshCacheSummary() {
  const invoke = window.__TAURI__?.core?.invoke;
  if (!invoke) {
    return;
  }
  try {
    const summary = await invoke("get_cache_summary");
    if (summary) {
      renderCacheSummary(summary);
    }
  } catch (_) {}
}

async function refreshCardState(gameId) {
  const invoke = window.__TAURI__?.core?.invoke;
  if (!invoke) {
    return;
  }
  try {
    const res = await invoke("get_card_state", { id: gameId });
    if (res?.cache_summary) {
      renderCacheSummary(res.cache_summary);
    }
    const game = allGames.find((g) => g.id === gameId);
    if (game) {
      let changed = false;
      if (res?.cache_status) {
        game.cache_status = res.cache_status;
        changed = true;
      }
      if (res && "estimate" in res) {
        const next = res.estimate || null;
        if (game.estimate !== next) {
          game.estimate = next;
          changed = true;
        }
      }
      if (res && "last_copy" in res) {
        const next = res.last_copy || null;
        if (game.last_copy !== next) {
          game.last_copy = next;
          changed = true;
        }
      }
      if (changed) {
        updateGameCard(gameId);
      }
    }
  } catch (_) {}
}

function effectiveStability(game) {
  if (!game) {
    return "stable";
  }
  if (isLocalCache(game.cache_status)) {
    return "stable";
  }
  return game.stability || "unknown";
}

function setPlayButtonsDisabled(disabled) {
  isPlaying = disabled;
  for (const btn of document.querySelectorAll("#games-grid .btn-play")) {
    const gid = btn.dataset.gameId;
    const game = allGames.find((g) => g.id === gid);
    const eff = effectiveStability(game);
    const unstable = eff === "unstable";
    const isThisRunning = runningGameId && gid === runningGameId;
    const otherRunning = Boolean(runningGameId && gid !== runningGameId);

    btn.disabled = disabled || otherRunning || isThisRunning || btn.dataset.hasExe !== "1";
    btn.classList.toggle("amber", unstable && !isThisRunning && !otherRunning);
    if (isThisRunning) {
      btn.textContent = "Em execução";
      btn.title = "";
    } else if (otherRunning) {
      btn.textContent = "Jogar";
      btn.title = "Feche o jogo em execução";
    } else if (unstable) {
      btn.textContent = "Jogar mesmo assim";
      btn.title = "O jogo parece estar mudando na nuvem";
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
    // Até haver 10 s de dados, mostra a faixa estimada pelo histórico; depois, o ETA real.
    const dataSecs = copyFirstByteTime ? (Date.now() - copyFirstByteTime) / 1000 : 0;
    if (dataSecs < 10 && p.estimate) {
      etaSpan.textContent = `Restante: ${p.estimate}`;
    } else {
      etaSpan.textContent = `Restante: ${formatEta(p.eta_secs)}`;
    }
    detailsEl.appendChild(etaSpan);
  }
}

function updateProgressUI(p) {
  const pct = Math.max(0, Math.min(100, Number(p.percent) || 0));
  if (p.bytes_done !== lastBytesDone) {
    lastBytesDone = p.bytes_done;
    lastBytesTime = Date.now();
  }
  if (p.bytes_done > 0 && copyFirstByteTime == null) {
    copyFirstByteTime = Date.now();
  }
  lastProgressPayload = p;
  document.getElementById("progress-fill").style.width = `${pct.toFixed(1)}%`;
  document.getElementById("play-status-text").textContent = `Copiando (${pct.toFixed(1)}%)`;
  document.getElementById("play-file-text").textContent = p.current_file || "";
  renderProgressDetails(p);
}

async function startPlay(game, confirmUnstable = false) {
  const invoke = window.__TAURI__?.core?.invoke;
  if (!invoke || isPlaying) {
    return;
  }
  if (confirmUnstable) {
    const msg = `O conteúdo de "${game.title}" parece estar mudando na nuvem. Jogar mesmo assim?`;
    const askConfirm = window.__TAURI__?.dialog?.confirm;
    const ok = askConfirm
      ? await askConfirm(msg, { title: "Jogo instável", kind: "warning" })
      : window.confirm(msg);
    if (!ok) {
      return;
    }
  }

  activePlayGameId = game.id;
  setPlayButtonsDisabled(true);
  lastBytesDone = -1;
  lastBytesTime = Date.now();
  lastProgressPayload = null;
  copyFirstByteTime = null;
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
    refreshCacheSummary();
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
    refreshCacheSummary();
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
  const handedOff = game.cache_status === "handed_off";
  const notInCloud =
    game.cache_status === "new_ssd" ||
    game.cache_status === "uploading" ||
    game.cache_status === "local_only";

  const msg = handedOff
    ? `Remover "${game.title}" do SSD? Atenção: este jogo foi entregue ao TeleDisco e o envio ainda não foi confirmado. Remova só depois de conferir a aba Transferências do TeleDisco.`
    : notInCloud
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
    const res = await invoke("remove_from_cache", {
      id: game.id,
      folder: game.folder || null,
      force: notInCloud || handedOff,
    });
    showBanner(`"${game.title}" removido do SSD.`);
    if (res?.cache_summary) {
      renderCacheSummary(res.cache_summary);
    }
    if (res?.gone) {
      allGames = allGames.filter((g) => g.id !== game.id);
      renderGames();
    } else {
      game.cache_status = res?.cache_status || "cloud";
      if (res?.stability) {
        game.stability = res.stability;
      }
      updateGameCard(game.id);
    }
    refreshCacheSummary();
  } catch (err) {
    showBanner(String(err), true);
  }
}

async function confirmHandoff(game) {
  const invoke = window.__TAURI__?.core?.invoke;
  if (!invoke) {
    return;
  }
  try {
    const res = await invoke("confirm_handoff_cmd", { id: game.id });
    if (res?.cache_summary) {
      renderCacheSummary(res.cache_summary);
    }
    game.cache_status = res?.cache_status || "ready";
    updateGameCard(game.id);
    showBanner(`Envio de "${game.title}" confirmado.`);
  } catch (err) {
    showBanner(String(err), true);
  }
}

function statusPillInfo(cacheStatus) {
  if (cacheStatus === "ready") {
    return { label: "Pronto no SSD", cls: "ready" };
  }
  if (cacheStatus === "handed_off") {
    return { label: "Entregue ao TeleDisco", cls: "handed_off" };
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
  const effStability = effectiveStability(game);
  const isUnstable = effStability === "unstable";
  const isVerifying = effStability === "unknown" && !isLocalCache(game.cache_status);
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

  if (!isThisRunning && isVerifying) {
    const verifyingPill = document.createElement("span");
    verifyingPill.className = "status-pill verifying";
    verifyingPill.textContent = "Verificando...";
    pills.appendChild(verifyingPill);
  }

  if (!isThisRunning && isUnstable) {
    const unstablePill = document.createElement("span");
    unstablePill.className = "status-pill unstable";
    const dot = document.createElement("span");
    dot.className = "blink-dot";
    const txt = document.createElement("span");
    txt.textContent = "Alterando...";
    unstablePill.appendChild(dot);
    unstablePill.appendChild(txt);
    pills.appendChild(unstablePill);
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

  if (game.estimate) {
    const estimateSpan = document.createElement("span");
    estimateSpan.className = "card-estimate";
    estimateSpan.textContent = `Download estimado: ${game.estimate}`;
    meta.appendChild(estimateSpan);
  }

  if (game.last_copy) {
    const lastCopySpan = document.createElement("span");
    lastCopySpan.className = "card-last-copy";
    lastCopySpan.textContent = game.last_copy;
    meta.appendChild(lastCopySpan);
  }

  info.appendChild(top);
  info.appendChild(meta);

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

  const gameSync = gameSyncByGame.get(game.id);
  if (gameSync) {
    const gsBox = document.createElement("div");
    gsBox.className = "card-save-sync";
    const gsLabel = document.createElement("span");
    gsLabel.className = gameSync.phase === "done" ? "card-game-sync-done" : "card-save-sync-label";
    gsLabel.textContent = gameSync.message || "";
    gsBox.appendChild(gsLabel);
    if (gameSync.phase === "syncing") {
      const track = document.createElement("div");
      track.className = "card-save-track";
      const fill = document.createElement("div");
      fill.className = "card-save-fill card-save-indeterminate";
      fill.style.width = "40%";
      track.appendChild(fill);
      gsBox.appendChild(track);
    }
    info.appendChild(gsBox);
  }

  if (game.cache_status === "handed_off") {
    const handoffNote = document.createElement("div");
    handoffNote.className = "handoff-note";
    handoffNote.textContent = "Confira a aba Transferências do TeleDisco";
    info.appendChild(handoffNote);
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
  } else if (isUnstable) {
    playBtn.textContent = "Jogar mesmo assim";
    playBtn.classList.add("amber");
    playBtn.title = "O jogo parece estar mudando na nuvem";
    playBtn.disabled = isPlaying || !game.exe;
  } else {
    playBtn.textContent = "Jogar";
    playBtn.disabled = isPlaying || !game.exe;
  }
  playBtn.addEventListener("click", () => startPlay(game, isUnstable));
  actions.appendChild(playBtn);

  if (game.cache_status === "handed_off") {
    const confirmBtn = document.createElement("button");
    confirmBtn.type = "button";
    confirmBtn.className = "btn-secondary";
    confirmBtn.textContent = "Confirmar envio concluído";
    confirmBtn.disabled = isPlaying || isThisRunning;
    confirmBtn.addEventListener("click", () => confirmHandoff(game));
    actions.appendChild(confirmBtn);
  }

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
    // O próprio comando recusa com diálogo quando o modo é "none" ou o jogo passa do teto.
    preloadBtn.disabled = isPlaying || Boolean(cardTransfer);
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
    await refreshHistorySummary();
  }

  syncPolicyValueVisibility();
  modal.classList.remove("hidden");
}

async function refreshHistorySummary() {
  const invoke = window.__TAURI__?.core?.invoke;
  const el = document.getElementById("settings-history");
  if (!invoke || !el) {
    return;
  }
  try {
    const res = await invoke("get_history_summary");
    el.textContent = res?.label || "";
  } catch (_) {}
}

async function clearHistory() {
  const invoke = window.__TAURI__?.core?.invoke;
  if (!invoke) {
    return;
  }
  const btn = document.getElementById("clear-history-btn");
  if (btn) {
    btn.disabled = true;
  }
  try {
    const res = await invoke("clear_history");
    const el = document.getElementById("settings-history");
    if (el && res?.label) {
      el.textContent = res.label;
    }
    showBanner("Histórico de transferências limpo.");
  } catch (err) {
    showBanner(String(err), true);
  } finally {
    if (btn) {
      btn.disabled = false;
    }
  }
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

function formatMmSs(totalSecs) {
  const s = Math.max(0, Math.floor(totalSecs));
  const mm = String(Math.floor(s / 60)).padStart(2, "0");
  const ss = String(s % 60).padStart(2, "0");
  return `${mm}:${ss}`;
}

function renderScanButton() {
  const btn = document.getElementById("scan-btn");
  if (!btn || !isScanning) {
    return;
  }
  const elapsed = (Date.now() - scanStartTime) / 1000;
  btn.textContent = `Varrendo ${scanDone} de ${scanTotal} jogos (${formatMmSs(elapsed)})`;
}

async function scanLibrary() {
  const invoke = window.__TAURI__?.core?.invoke;
  if (!invoke || isScanning) {
    return;
  }

  const btn = document.getElementById("scan-btn");
  isScanning = true;
  btn.disabled = true;
  scanDone = 0;
  scanTotal = 0;
  scanStartTime = Date.now();
  if (scanTimerId) {
    clearInterval(scanTimerId);
  }
  scanTimerId = setInterval(renderScanButton, 1000);
  renderScanButton();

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
    if (scanTimerId) {
      clearInterval(scanTimerId);
      scanTimerId = null;
    }
    btn.disabled = false;
    btn.textContent = "Atualizar Biblioteca";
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

  listen("scan-progress", (event) => {
    const p = event?.payload;
    if (!p) {
      return;
    }
    scanDone = Number(p.done || 0);
    scanTotal = Number(p.total || 0);
    renderScanButton();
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
      updateGameCard(game.id);
      refreshCardState(game.id);
    }
    if (p.message) {
      showBanner(p.message, !p.ok && !p.cancelled);
    }
    if (!p.cancelled) {
      maybeStartNextAutoUpload();
    }
  });

  listen("stability-updated", (event) => {
    const updates = Array.isArray(event?.payload) ? event.payload : [];
    for (const u of updates) {
      const game = allGames.find((g) => g.id === u.id);
      if (game) {
        game.stability = u.stability || "unknown";
        if (typeof u.size_bytes === "number") {
          game.size_bytes = u.size_bytes;
        }
        updateGameCard(u.id);
      }
    }
  });

  // Atualiza o uso do cache e o espaço livre automaticamente a cada 30 s.
  setInterval(async () => {
    const invoke = window.__TAURI__?.core?.invoke;
    if (!invoke) {
      return;
    }
    try {
      const summary = await invoke("get_cache_summary");
      if (summary) {
        renderCacheSummary(summary);
        return;
      }
      const free = await invoke("get_free_space");
      if (lastCacheSummary && typeof free === "number") {
        lastCacheSummary.free_bytes = free;
        renderCacheSummary(lastCacheSummary);
      }
    } catch (_) {}
  }, 30000);

  // O backend pede para abrir as Configurações (botão "Abrir configurações" dos diálogos).
  listen("open-settings", () => {
    openSettings();
  });

  listen("play-status", (event) => {
    const payload = event?.payload;
    if (!payload) {
      return;
    }
    const gid = payload.game_id || activePlayGameId;
    setPlayBar(payload.phase, payload.message);

    if (
      payload.phase === "running" ||
      payload.phase === "syncing_saves" ||
      payload.phase === "syncing_game" ||
      payload.phase === "game_synced" ||
      payload.phase === "finished" ||
      payload.phase === "error"
    ) {
      if (stallTimerId) {
        clearInterval(stallTimerId);
        stallTimerId = null;
      }
      lastProgressPayload = null;
    }

    if (payload.phase === "staging") {
      if (gid) {
        const game = allGames.find((item) => item.id === gid);
        if (game && game.cache_status === "cloud") {
          game.cache_status = "staging";
          updateGameCard(gid);
        }
      }
      refreshCacheSummary();
    }

    if (payload.phase === "syncing_game") {
      if (gid) {
        gameSyncByGame.set(gid, {
          phase: "syncing",
          message: payload.message || "Enviando alterações...",
        });
        updateGameCard(gid);
      }
    }

    if (payload.phase === "game_synced") {
      if (gid) {
        const oldTimer = gameSyncDoneTimers.get(gid);
        if (oldTimer) {
          clearTimeout(oldTimer);
        }
        gameSyncByGame.set(gid, {
          phase: "done",
          message: payload.message || "Arquivos enviados",
        });
        updateGameCard(gid);
        refreshCardState(gid);
        const timerId = setTimeout(() => {
          gameSyncByGame.delete(gid);
          gameSyncDoneTimers.delete(gid);
          updateGameCard(gid);
        }, 5000);
        gameSyncDoneTimers.set(gid, timerId);
      }
    }

    if (payload.phase === "running" && gid) {
      const running = allGames.find((item) => item.id === gid);
      if (running && running.cache_status === "staging") {
        running.cache_status = "ready";
      }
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
        refreshCardState(gid);
      } else if (prevRunning) {
        updateGameCard(prevRunning);
      }
      refreshCacheSummary();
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
  const clearHistoryBtn = document.getElementById("clear-history-btn");
  if (clearHistoryBtn) {
    clearHistoryBtn.addEventListener("click", clearHistory);
  }

  setupEvents();
  const showedRecoveryBanner = await recoverOnStartup();
  await loadGames(showedRecoveryBanner);
});
