const BYTES_PER_MB = 1024 * 1024;
const BYTES_PER_GB = 1024 * 1024 * 1024;

let allGames = [];
let activeFilter = "all";
let isPlaying = false;
let isScanning = false;
let firstConfigPrompted = false;
let lastBytesDone = 0;
let lastBytesTime = 0;
let lastProgressPayload = null;
let stallTimerId = null;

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
  for (const btn of document.querySelectorAll(".btn-play")) {
    btn.disabled = disabled || btn.dataset.hasExe !== "1";
  }
  for (const btn of document.querySelectorAll(".btn-remove")) {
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

  if (game.recent_upload) {
    const askConfirm = window.__TAURI__?.dialog?.confirm;
    const msg = `Arquivos de "${game.title}" foram alterados há poucos minutos (pode haver upload em andamento). Deseja jogar mesmo assim?`;
    const ok = askConfirm
      ? await askConfirm(msg, { title: "Upload recente", kind: "warning" })
      : window.confirm(msg);
    if (!ok) {
      return;
    }
  }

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
    await invoke("play_game", { id: game.id });
  } catch (err) {
    if (stallTimerId) {
      clearInterval(stallTimerId);
      stallTimerId = null;
    }
    setPlayBar("error", String(err));
    setPlayButtonsDisabled(false);
  }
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
  const askConfirm = window.__TAURI__?.dialog?.confirm;
  const confirmed = askConfirm
    ? await askConfirm(`Remover "${game.title}" do cache SSD? Os arquivos na nuvem não serão apagados.`, {
        title: "Remover do SSD",
        kind: "warning",
      })
    : window.confirm(`Remover "${game.title}" do cache SSD?`);

  if (!confirmed) {
    return;
  }

  try {
    await invoke("remove_from_cache", { id: game.id });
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
    const card = document.createElement("article");
    card.className = "card";

    const info = document.createElement("div");

    const top = document.createElement("div");
    top.className = "card-top";

    const title = document.createElement("h2");
    title.className = "card-title";
    title.textContent = game.title;

    const pills = document.createElement("div");
    pills.className = "card-pills";

    const pillInfo = statusPillInfo(game.cache_status);
    const pill = document.createElement("span");
    pill.className = `status-pill ${pillInfo.cls}`;
    pill.textContent = pillInfo.label;
    pills.appendChild(pill);

    if (game.recent_upload) {
      const warnPill = document.createElement("span");
      warnPill.className = "status-pill warn";
      warnPill.textContent = "Upload recente";
      pills.appendChild(warnPill);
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

    const actions = document.createElement("div");
    actions.className = "card-actions";

    const playBtn = document.createElement("button");
    playBtn.type = "button";
    playBtn.className = "btn-play";
    playBtn.textContent = "Jogar";
    playBtn.dataset.hasExe = game.exe ? "1" : "0";
    playBtn.disabled = isPlaying || !game.exe;
    playBtn.addEventListener("click", () => startPlay(game));
    actions.appendChild(playBtn);

    if (game.cache_status !== "cloud") {
      const removeBtn = document.createElement("button");
      removeBtn.type = "button";
      removeBtn.className = "btn-remove";
      removeBtn.textContent = "Remover do SSD";
      removeBtn.disabled = isPlaying;
      removeBtn.addEventListener("click", () => removeFromCache(game));
      actions.appendChild(removeBtn);
    }

    card.appendChild(info);
    card.appendChild(actions);
    grid.appendChild(card);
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
    renderCacheSummary(res.cache_summary);

    if (!preserveBanner) {
      showBanner(res.message || "");
    }

    renderGames();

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
      } else {
        document.getElementById("cfg-threads").value = "8";
        document.getElementById("cfg-policy-mode").value = "limit_gb";
        document.getElementById("cfg-policy-value").value = "80";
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
  errBox.classList.add("hidden");

  const payload = {
    library_root: document.getElementById("cfg-library-root").value,
    cache_root: document.getElementById("cfg-cache-root").value,
    threads: Number(document.getElementById("cfg-threads").value) || 0,
    policy_mode: document.getElementById("cfg-policy-mode").value,
    policy_value: Number(document.getElementById("cfg-policy-value").value) || 0,
  };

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

  listen("play-status", (event) => {
    const payload = event?.payload;
    if (!payload) {
      return;
    }
    setPlayBar(payload.phase, payload.message);
    if (payload.phase === "running" || payload.phase === "finished" || payload.phase === "error") {
      if (stallTimerId) {
        clearInterval(stallTimerId);
        stallTimerId = null;
      }
      lastProgressPayload = null;
    }
    if (payload.phase === "finished") {
      setPlayButtonsDisabled(false);
      loadGames();
    } else if (payload.phase === "error") {
      setPlayButtonsDisabled(false);
    }
  });
}

document.addEventListener("DOMContentLoaded", () => {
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

  setupEvents();
  loadGames();
});
