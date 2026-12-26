// tac•tus local display UI (landscape touchscreen). Shares the /ws protocol with app.js.
(() => {
  "use strict";

  const BACKOFF_MS = [250, 500, 1000, 2000];
  const STALE_TIMEOUT_MS = 6000;
  const WATCHDOG_INTERVAL_MS = 2000;
  const DRAG_SETTLE_MS = 250;
  const OFFSET_THROTTLE_MS = 50;
  const MAX_MIDI_OUTPUTS = 8;
  const PHASE_SNAP_MS = 35;
  const PHASE_BLEND_ALPHA = 0.35;
  const BACKWARD_GUARD_MS = 25;
  const BRIGHTNESS_THROTTLE_MS = 60;
  const POWER_CONFIRM_MS = 4000;
  // Swallow the click that follows the touch that woke a dimmed display.
  const WAKE_SWALLOW_MS = 700;
  const STATS_INTERVAL_MS = 2000;
  const TEMP_WARN_C = 70;
  const TEMP_HOT_C = 80;
  const CPU_WARN_PCT = 90;
  const TAB_STORAGE_KEY = "tactus-display-tab";
  // Phase bar refresh on the Play tab (~25 fps). Beat changes are painted exactly on
  // the beat; other tabs only wake on beats (header dot). A 60 fps loop kept the
  // Raspberry Pi 3 renderer and GPU process busy even while stopped.
  const PHASE_FRAME_MS = 40;

  const localUiHash =
    document.querySelector('meta[name="tactus-ui-hash"]')?.getAttribute("content") || "";

  const $ = (id) => document.getElementById(id);
  const all = (selector) => Array.from(document.querySelectorAll(selector));

  const els = {
    brandDot: $("brand-dot"),
    connPill: $("conn-pill"),
    peersPill: $("peers-pill"),
    dirLabel: $("dir-label"),
    transportBadge: $("transport-badge"),
    lockBadge: $("lock-badge"),
    bpmValue: $("bpm-value"),
    bpmNudgeRow: $("bpm-nudge-row"),
    bpmStepButtons: all("[data-bpm-delta]"),
    midiDiagRow: $("midi-diag-row"),
    diagLabel1: $("diag-label-1"),
    diagLabel2: $("diag-label-2"),
    diagLong: $("diag-long"),
    diagFast: $("diag-fast"),
    diagPhase: $("diag-phase"),
    beatStrip: $("beat-strip"),
    phaseBarFill: $("phase-bar-fill"),
    playStopBtn: $("play-stop-btn"),
    resyncBtn: $("resync-btn"),
    dirButtons: all("[data-dir]"),
    quantumButtons: all("[data-quantum]"),
    startStopToggle: $("start-stop-toggle"),
    clockThruBlock: $("clock-thru-block"),
    clockThruToggle: $("clock-thru-toggle"),
    roundBpmBlock: $("round-bpm-block"),
    roundBpmToggle: $("round-bpm-toggle"),
    cdjBlock: $("cdj-block"),
    cdjStatus: $("cdj-status"),
    cdjFollowButtons: all("[data-cdj-follow]"),
    cdjPlayers: $("cdj-players"),
    offsetReadout: $("offset-readout"),
    offsetReset: $("offset-reset"),
    offsetMinus: $("offset-minus"),
    offsetPlus: $("offset-plus"),
    offsetSlider: $("offset-slider"),
    midiInSelect: $("midi-in"),
    midiInStatus: $("midi-in-status"),
    midiOutList: $("midi-out-list"),
    midiOutStatus: $("midi-out-status"),
    midiEmptyHint: $("midi-empty-hint"),
    cvEnableToggle: $("cv-enable-toggle"),
    cvStatusSub: $("cv-status-sub"),
    cvWarning: $("cv-warning"),
    cvWarningTitle: $("cv-warning-title"),
    cvWarningDetail: $("cv-warning-detail"),
    cvLevelButtons: all("[data-cv-level]"),
    cvLevelReadout: $("cv-level-readout"),
    cvPpqnButtons: all("[data-cv-ppqn]"),
    cvBipolarButtons: all("[data-cv-bipolar]"),
    cvCards: $("cv-cards"),
    cvResetStopToggle: $("cv-reset-stop-toggle"),
    cvOffsetReadout: $("cv-offset-readout"),
    cvOffsetReset: $("cv-offset-reset"),
    cvOffsetMinus: $("cv-offset-minus"),
    cvOffsetPlus: $("cv-offset-plus"),
    cvOffsetSlider: $("cv-offset-slider"),
    brightnessBlock: $("brightness-block"),
    brightnessSlider: $("brightness-slider"),
    brightnessReadout: $("brightness-readout"),
    sysPill: $("sys-pill"),
    cpuVal: $("cpu-val"),
    tempVal: $("temp-val"),
    uvPill: $("uv-pill"),
    apPill: $("ap-pill"),
    dimBlock: $("dim-block"),
    dimReadout: $("dim-readout"),
    dimButtons: all("[data-dim-after]"),
    systemUnavailable: $("system-unavailable"),
    powerBlock: $("power-block"),
    powerButtons: all("[data-power-action]"),
    powerStatus: $("power-status"),
    powerOverlay: $("power-overlay"),
    powerOverlayText: $("power-overlay-text"),
    tabs: all("[data-tab]"),
    panels: all("[data-panel]"),
  };

  let ws = null;
  let reconnectAttempt = 0;
  let reconnectTimer = null;
  let lastMessageAt = 0;
  let latestState = null;
  let lastRenderedBeats = 0;
  let lastActiveBeatIdx = -1;
  let phaseTimer = null;
  let lastPhaseTransform = "";
  let currentTab = "play";
  const phaseClock = {
    valid: false,
    anchorPhase: 0,
    anchorTimeMs: 0,
    bpm: 120,
    quantum: 4,
    beatCount: 4,
  };
  let lastInSignature = null;
  let lastOutSignature = null;
  let lastCdjSignature = null;
  let resyncTimer = null;
  let brightnessTimer = null;
  let brightnessPending = null;
  let brightnessDragging = false;
  let powerArmed = null;
  let powerArmTimer = null;
  let hasBacklight = false;
  let dimAfterS = 0;
  let dimmed = false;
  let idleTimer = null;
  let swallowUntil = 0;

  // ---------------------------------------------------------------- tabs

  function showTab(name) {
    const known = els.tabs.some((tab) => tab.dataset.tab === name);
    const target = known ? name : "play";
    currentTab = target;
    for (const tab of els.tabs) {
      const active = tab.dataset.tab === target;
      tab.classList.toggle("active", active);
      tab.setAttribute("aria-selected", String(active));
    }
    for (const panel of els.panels) {
      panel.classList.toggle("hidden", panel.dataset.panel !== target);
    }
    try {
      window.sessionStorage.setItem(TAB_STORAGE_KEY, target);
    } catch (_err) {
      // Ignore storage restrictions.
    }
    if (target === "system") {
      void refreshSystemControls();
    } else {
      disarmPower();
    }
    // Re-time the phase loop for the new tab (fast on Play, beat-only elsewhere).
    stopPhaseLoop(false);
    startPhaseLoop();
  }

  // ------------------------------------------------------- connection

  function setConnectionStatus(status) {
    if (status === "live") {
      setText(els.connPill, "LIVE");
      setClassName(els.connPill, "pill pill-live");
    } else if (status === "offline") {
      setText(els.connPill, "OFFLINE");
      setClassName(els.connPill, "pill pill-offline");
    } else {
      setText(els.connPill, "RECONNECTING");
      setClassName(els.connPill, "pill pill-reconnecting");
    }
  }

  function clearReconnectTimer() {
    if (reconnectTimer !== null) {
      clearTimeout(reconnectTimer);
      reconnectTimer = null;
    }
  }

  function scheduleReconnect(immediate) {
    clearReconnectTimer();
    const delay = immediate ? 0 : BACKOFF_MS[Math.min(reconnectAttempt, BACKOFF_MS.length - 1)];
    reconnectAttempt += 1;
    setConnectionStatus("reconnecting");
    reconnectTimer = setTimeout(connectWebSocket, delay);
  }

  function closeSocketCleanly() {
    if (!ws) {
      return;
    }
    const socket = ws;
    ws = null;
    socket.onopen = null;
    socket.onmessage = null;
    socket.onerror = null;
    socket.onclose = null;
    try {
      socket.close();
    } catch (_err) {
      // Ignore close errors.
    }
  }

  async function checkUiVersion() {
    if (!localUiHash) {
      return;
    }
    try {
      const resp = await fetch("/healthz", { cache: "no-store" });
      if (!resp.ok) {
        return;
      }
      const data = await resp.json();
      const remoteHash = typeof data?.ui_hash === "string" ? data.ui_hash : "";
      if (!remoteHash || remoteHash === localUiHash) {
        return;
      }
      const reloadKey = `tactus-display-reloaded-${remoteHash}`;
      let alreadyTried = false;
      try {
        alreadyTried = window.sessionStorage.getItem(reloadKey) === "1";
        if (!alreadyTried) {
          window.sessionStorage.setItem(reloadKey, "1");
        }
      } catch (_err) {
        // Ignore storage restrictions and reload once.
      }
      if (!alreadyTried) {
        window.location.reload();
      }
    } catch (_err) {
      // Ignore transient network errors during reconnect.
    }
  }

  function connectWebSocket() {
    clearReconnectTimer();
    if (ws && (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING)) {
      return;
    }
    closeSocketCleanly();
    const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
    const socket = new WebSocket(`${proto}//${window.location.host}/ws`);
    ws = socket;
    setConnectionStatus("reconnecting");

    socket.onopen = () => {
      if (ws !== socket) {
        return;
      }
      reconnectAttempt = 0;
      lastMessageAt = Date.now();
      setConnectionStatus("live");
      void checkUiVersion();
      void refreshSystemControls();
    };
    socket.onmessage = (event) => {
      if (ws !== socket) {
        return;
      }
      lastMessageAt = Date.now();
      try {
        renderState(JSON.parse(event.data));
      } catch (_err) {
        // Ignore malformed payloads.
      }
    };
    socket.onerror = () => {
      if (ws === socket) {
        setConnectionStatus("reconnecting");
      }
    };
    socket.onclose = () => {
      if (ws !== socket) {
        return;
      }
      ws = null;
      stopPhaseLoop(true);
      scheduleReconnect(false);
    };
  }

  function sendCommand(cmd) {
    if (!ws || ws.readyState !== WebSocket.OPEN) {
      return false;
    }
    try {
      ws.send(JSON.stringify(cmd));
      return true;
    } catch (_err) {
      return false;
    }
  }

  function sendMidiPorts(input, outputs) {
    const sent = sendCommand({ select_midi_ports: { input, outputs } });
    if (sent && latestState) {
      latestState.midi_input_match = input;
      latestState.midi_output_matches = outputs.slice();
    }
    return sent;
  }

  // ------------------------------------------------------------ helpers

  function formatSignedMs(value) {
    const rounded = Math.round(value * 2) / 2;
    const prefix = rounded > 0 ? "+" : "";
    return `${prefix}${rounded.toFixed(1)} ms`;
  }

  function snapHalfMs(value) {
    const clamped = Math.max(-50, Math.min(50, Number.isFinite(value) ? value : 0));
    return Math.round(clamped * 2) / 2;
  }

  function clampBpm(value) {
    return Math.max(20, Math.min(300, Math.round(value * 10) / 10));
  }

  function setAttr(el, name, value) {
    if (el.getAttribute(name) !== value) {
      el.setAttribute(name, value);
    }
  }

  function setSwitch(el, on) {
    setAttr(el, "aria-checked", String(Boolean(on)));
  }

  function bindSwitch(el, command) {
    el.addEventListener("click", () => {
      const next = el.getAttribute("aria-checked") !== "true";
      if (sendCommand({ [command]: next })) {
        setSwitch(el, next);
      }
    });
  }

  // ------------------------------------------------------- MIDI ports

  function matchesRule(port, rule) {
    const needle = rule.trim().toLowerCase();
    if (!needle) {
      return false;
    }
    if (port.id === rule.trim()) {
      return true;
    }
    const combined = `${port.card_name} ${port.port_name}`.toLowerCase();
    return (
      port.id.toLowerCase().includes(needle) ||
      port.card_name.toLowerCase().includes(needle) ||
      port.port_name.toLowerCase().includes(needle) ||
      combined.includes(needle)
    );
  }

  function persistentMatchValue(port, eligiblePorts) {
    for (const candidate of [port.port_name, `${port.card_name} ${port.port_name}`, port.id]) {
      const trimmed = candidate.trim();
      if (trimmed && eligiblePorts.filter((p) => matchesRule(p, trimmed)).length === 1) {
        return trimmed;
      }
    }
    return port.id;
  }

  function findMatchedPort(eligiblePorts, rule) {
    const trimmed = rule.trim();
    if (!trimmed) {
      return null;
    }
    return (
      eligiblePorts.find((p) => p.id === trimmed) ||
      eligiblePorts.find((p) => matchesRule(p, trimmed)) ||
      null
    );
  }

  function formatPortTitle(port) {
    const card = port.card_name.trim();
    const name = port.port_name.trim();
    if (!card || name.toLowerCase().startsWith(card.toLowerCase())) {
      return name || port.id;
    }
    return `${card} — ${name}`;
  }

  function setPortStatus(el, text, kind) {
    setText(el, text);
    setClassName(el, `port-status port-${kind}`);
  }

  function renderInputPortSelect(state) {
    const eligible = (state.available_midi_ports || []).filter((p) => p.can_read);
    const selectedId = state.selected_midi_input || null;
    const matchRule = state.midi_input_match || "";

    if (selectedId) {
      setPortStatus(els.midiInStatus, `Attached (${selectedId})`, "ok");
    } else if (matchRule) {
      setPortStatus(els.midiInStatus, `Waiting for "${matchRule}"`, "wait");
    } else {
      setPortStatus(els.midiInStatus, "Disabled", "off");
    }

    const sig = JSON.stringify({
      eligible: eligible.map((p) => [p.id, p.card_name, p.port_name]),
      selectedId,
      matchRule,
    });
    if (sig === lastInSignature) {
      return;
    }
    lastInSignature = sig;

    els.midiInSelect.innerHTML = "";
    const noneOpt = document.createElement("option");
    noneOpt.value = "";
    setText(noneOpt, "Disabled (None)");
    els.midiInSelect.appendChild(noneOpt);

    let chosenValue = "";
    let matched = false;
    for (const port of eligible) {
      const opt = document.createElement("option");
      opt.value = persistentMatchValue(port, eligible);
      setText(opt, `${formatPortTitle(port)} (${port.id})`);
      if (selectedId && port.id === selectedId) {
        chosenValue = opt.value;
        matched = true;
      }
      els.midiInSelect.appendChild(opt);
    }
    if (!matched && matchRule) {
      const waitOpt = document.createElement("option");
      waitOpt.value = matchRule;
      setText(waitOpt, `Waiting for "${matchRule}" (unplugged)`);
      els.midiInSelect.appendChild(waitOpt);
      chosenValue = matchRule;
    }
    els.midiInSelect.value = chosenValue;
  }

  function portRow(tagName, className, titleText, subText) {
    const row = document.createElement(tagName);
    setClassName(row, className);
    const main = document.createElement("div");
    setClassName(main, "port-row-main");
    const title = document.createElement("span");
    setClassName(title, "port-row-name");
    setText(title, titleText);
    const sub = document.createElement("span");
    setClassName(sub, "port-row-sub");
    setText(sub, subText);
    main.append(title, sub);
    const meta = document.createElement("div");
    setClassName(meta, "port-row-meta");
    row.append(main, meta);
    return { row, meta };
  }

  function addTag(meta, className, text) {
    const tag = document.createElement("span");
    setClassName(tag, `port-tag ${className}`);
    setText(tag, text);
    meta.appendChild(tag);
  }

  function toggleOutput(port) {
    const input = latestState ? latestState.midi_input_match || "" : "";
    const rules = latestState ? latestState.midi_output_matches || [] : [];
    const eligible = (latestState ? latestState.available_midi_ports || [] : []).filter(
      (p) => p.can_write
    );
    const isSelected = rules.some((rule) => findMatchedPort(eligible, rule)?.id === port.id);
    let next;
    if (isSelected) {
      next = rules.filter((rule) => findMatchedPort(eligible, rule)?.id !== port.id);
    } else {
      if (rules.length >= MAX_MIDI_OUTPUTS) {
        return;
      }
      next = [...rules, persistentMatchValue(port, eligible)];
    }
    sendMidiPorts(input, next);
  }

  function renderOutputPortList(state) {
    const eligible = (state.available_midi_ports || []).filter((p) => p.can_write);
    const selectedIds = state.selected_midi_outputs || [];
    const matchRules = state.midi_output_matches || [];
    const isMidiToLink = state.telemetry?.direction === "midi_to_link";
    const clockThru = Boolean(state.telemetry?.clock_thru);
    const selectedInputId = state.selected_midi_input || null;
    const matchedByRule = matchRules.map((rule) => findMatchedPort(eligible, rule));
    const unmatchedRules = matchRules.filter((_rule, idx) => !matchedByRule[idx]);

    if (selectedIds.length > 0 && unmatchedRules.length > 0) {
      setPortStatus(els.midiOutStatus, `${selectedIds.length} attached, ${unmatchedRules.length} waiting`, "ok");
    } else if (selectedIds.length > 0) {
      setPortStatus(els.midiOutStatus, `${selectedIds.length} attached`, "ok");
    } else if (matchRules.length > 0) {
      setPortStatus(els.midiOutStatus, `Waiting (${matchRules.length})`, "wait");
    } else {
      setPortStatus(els.midiOutStatus, "Disabled", "off");
    }

    const sig = JSON.stringify({
      eligible: eligible.map((p) => [p.id, p.card_name, p.port_name]),
      selectedIds,
      matchRules,
      selectedInputId,
      isMidiToLink,
      clockThru,
    });
    if (sig === lastOutSignature) {
      return;
    }
    lastOutSignature = sig;
    els.midiOutList.innerHTML = "";

    if (eligible.length === 0 && unmatchedRules.length === 0) {
      const empty = document.createElement("div");
      setClassName(empty, "control-sub");
      setText(empty, "No writable MIDI outputs connected.");
      els.midiOutList.appendChild(empty);
      return;
    }

    for (const port of eligible) {
      const isAttached = selectedIds.includes(port.id);
      const isSelected = isAttached || matchedByRule.some((m) => m && m.id === port.id);
      const atLimit = !isSelected && matchRules.length >= MAX_MIDI_OUTPUTS;
      const { row, meta } = portRow(
        "button",
        `port-row${isSelected ? " selected" : ""}${atLimit ? " disabled" : ""}`,
        formatPortTitle(port),
        port.id
      );
      row.type = "button";
      row.disabled = atLimit;
      row.setAttribute("aria-pressed", String(isSelected));
      if (isAttached) {
        if (isMidiToLink && selectedInputId && port.id === selectedInputId) {
          addTag(meta, "tag-loop", "IN · loop blocked");
        } else if (isMidiToLink && clockThru) {
          addTag(meta, "tag-relay", "Relay");
        } else if (isMidiToLink) {
          addTag(meta, "tag-idle", "Idle");
        } else {
          addTag(meta, "tag-active", "Active");
        }
      } else if (isSelected) {
        addTag(meta, "tag-wait", "Attaching");
      } else if (atLimit) {
        addTag(meta, "tag-idle", "Max 8");
      }
      const check = document.createElement("span");
      setClassName(check, "port-check");
      check.setAttribute("aria-hidden", "true");
      setText(check, "✓");
      meta.appendChild(check);
      row.addEventListener("click", () => toggleOutput(port));
      els.midiOutList.appendChild(row);
    }

    for (const rule of unmatchedRules) {
      const { row, meta } = portRow(
        "div",
        "port-row unplugged",
        rule,
        "Unplugged — auto-attaches when reconnected"
      );
      addTag(meta, "tag-wait", "Waiting");
      const removeBtn = document.createElement("button");
      removeBtn.type = "button";
      setClassName(removeBtn, "port-remove-btn");
      setText(removeBtn, "Remove");
      removeBtn.addEventListener("click", () => {
        const input = latestState ? latestState.midi_input_match || "" : "";
        const rules = latestState ? latestState.midi_output_matches || [] : matchRules;
        sendMidiPorts(input, rules.filter((r) => r !== rule));
      });
      meta.appendChild(removeBtn);
      els.midiOutList.appendChild(row);
    }
  }

  // ------------------------------------------------- beat / phase clock

  function rebuildBeatStrip(beatCount) {
    els.beatStrip.innerHTML = "";
    els.beatStrip.style.gridTemplateColumns = `repeat(${Math.min(beatCount, 8)}, 1fr)`;
    for (let i = 0; i < beatCount; i += 1) {
      const cell = document.createElement("div");
      setClassName(cell, "beat-cell");
      setText(cell, String(i + 1));
      els.beatStrip.appendChild(cell);
    }
    lastRenderedBeats = beatCount;
    lastActiveBeatIdx = -1;
  }

  function wrapPhase(phase, quantum) {
    return ((phase % quantum) + quantum) % quantum;
  }

  function shortestPhaseDelta(target, current, quantum) {
    let delta = wrapPhase(target - current, quantum);
    if (delta > quantum * 0.5) {
      delta -= quantum;
    }
    return delta;
  }

  function predictPhase(nowMs) {
    const dtMs = Math.max(0, nowMs - phaseClock.anchorTimeMs);
    return wrapPhase(
      phaseClock.anchorPhase + dtMs * (phaseClock.bpm / 60000),
      phaseClock.quantum
    );
  }

  function syncPhaseClock(t, nowMs) {
    const quantum = Number.isFinite(t.quantum) && t.quantum > 0 ? t.quantum : 4;
    const beatCount = Math.max(1, Math.min(16, Math.round(quantum)));
    const bpm = Number.isFinite(t.bpm_link) && t.bpm_link > 0 ? t.bpm_link : 120;
    const serverPhase = wrapPhase(Number.isFinite(t.beat_phase) ? t.beat_phase : 0, quantum);

    if (
      !phaseClock.valid ||
      Math.abs(quantum - phaseClock.quantum) > 1e-6 ||
      Math.abs(bpm - phaseClock.bpm) > 0.05
    ) {
      Object.assign(phaseClock, {
        valid: true,
        anchorPhase: serverPhase,
        anchorTimeMs: nowMs,
        bpm,
        quantum,
        beatCount,
      });
      return;
    }

    const predicted = predictPhase(nowMs);
    const errBeats = shortestPhaseDelta(serverPhase, predicted, quantum);
    const errMs = (errBeats * 60000) / bpm;
    const predBeat = Math.floor(predicted) % beatCount;
    const serverBeat = Math.floor(serverPhase) % beatCount;

    let nextPhase;
    if (Math.abs(errMs) > PHASE_SNAP_MS || (errBeats > 0 && serverBeat !== predBeat)) {
      nextPhase = serverPhase;
    } else if (errBeats < 0 && serverBeat !== predBeat && Math.abs(errMs) <= BACKWARD_GUARD_MS) {
      nextPhase = predBeat;
    } else {
      nextPhase = wrapPhase(predicted + errBeats * PHASE_BLEND_ALPHA, quantum);
    }
    Object.assign(phaseClock, {
      anchorPhase: nextPhase,
      anchorTimeMs: nowMs,
      bpm,
      quantum,
      beatCount,
    });
  }

  function paintPhase(phase) {
    if (phaseClock.beatCount !== lastRenderedBeats) {
      rebuildBeatStrip(phaseClock.beatCount);
    }
    const activeIdx = Math.min(phaseClock.beatCount - 1, Math.max(0, Math.floor(phase)));
    if (activeIdx !== lastActiveBeatIdx) {
      const cells = els.beatStrip.children;
      for (let i = 0; i < cells.length; i += 1) {
        cells[i].classList.toggle("active", i === activeIdx);
        cells[i].classList.toggle("downbeat", i === 0 && activeIdx === 0);
      }
      els.brandDot.classList.toggle(
        "downbeat",
        activeIdx === 0 && Boolean(latestState?.telemetry?.is_playing)
      );
      lastActiveBeatIdx = activeIdx;
    }
    const progress = Math.max(0, Math.min(1, phase / phaseClock.quantum));
    const transform = `scaleX(${progress.toFixed(3)})`;
    if (transform !== lastPhaseTransform) {
      els.phaseBarFill.style.transform = transform;
      lastPhaseTransform = transform;
    }
  }

  function nextPhaseDelayMs(phase) {
    // Land just after the next integer beat so the beat cell switches on time.
    const msPerBeat = 60000 / phaseClock.bpm;
    const toBeatMs = (Math.floor(phase) + 1 - phase) * msPerBeat + 1;
    const delay = currentTab === "play" && !document.hidden
      ? Math.min(PHASE_FRAME_MS, toBeatMs)
      : toBeatMs;
    return Math.max(1, delay);
  }

  function stepPhaseFrame() {
    phaseTimer = null;
    if (!phaseClock.valid || !ws || ws.readyState !== WebSocket.OPEN) {
      return;
    }
    const phase = predictPhase(performance.now());
    paintPhase(phase);
    phaseTimer = window.setTimeout(stepPhaseFrame, nextPhaseDelayMs(phase));
  }

  function startPhaseLoop() {
    if (phaseTimer === null && phaseClock.valid && ws && ws.readyState === WebSocket.OPEN) {
      phaseTimer = window.setTimeout(stepPhaseFrame, 0);
    }
  }

  function stopPhaseLoop(invalidate) {
    if (phaseTimer !== null) {
      window.clearTimeout(phaseTimer);
      phaseTimer = null;
    }
    if (invalidate) {
      phaseClock.valid = false;
      els.brandDot.classList.remove("downbeat");
    }
  }

  // ------------------------------------------------------------- render

  // Write DOM text/classes only when they change: identical writes still force
  // style and layout work on every state message (10+ per second).
  function setText(el, text) {
    const value = String(text);
    if (el.textContent !== value) {
      el.textContent = value;
    }
  }

  function setClassName(el, value) {
    if (el.className !== value) {
      el.className = value;
    }
  }

  function setBadge(el, text, kind) {
    setText(el, text);
    setClassName(el, `badge badge-${kind}`);
  }

  function renderState(state) {
    if (!state || !state.telemetry) {
      return;
    }
    latestState = state;
    const t = state.telemetry;
    const isLinkToMidi = t.direction === "link_to_midi";
    const isMidiToLink = t.direction === "midi_to_link";
    const isCdj = t.direction === "cdj_to_link";

    setText(els.peersPill, `${t.link_peers} LINK`);
    setClassName(els.peersPill, t.link_peers > 0 ? "pill pill-live" : "pill pill-neutral");
    setText(els.dirLabel, isLinkToMidi
      ? "LINK → MIDI"
      : isCdj
        ? "CDJ → LINK"
        : "MIDI → LINK");
    setBadge(els.transportBadge, t.is_playing ? "PLAYING" : "STOPPED", t.is_playing ? "playing" : "stopped");

    if (isLinkToMidi) {
      setBadge(els.lockBadge, "LINK CLOCK", "master");
    } else if (isCdj) {
      if (t.lock_state === "locked") {
        setBadge(els.lockBadge, "CDJ LOCKED", "locked");
      } else {
        setBadge(els.lockBadge, "NO BEATS", "unlocked");
      }
    } else if (t.lock_state === "locked") {
      setBadge(els.lockBadge, "LOCKED", "locked");
    } else if (t.lock_state === "acquiring") {
      setBadge(els.lockBadge, "ACQUIRING", "acquiring");
    } else {
      setBadge(els.lockBadge, "UNLOCKED", "unlocked");
    }

    setText(els.bpmValue, t.bpm_link.toFixed(1));
    els.bpmNudgeRow.classList.toggle("hidden", !isLinkToMidi);
    els.midiDiagRow.classList.toggle("hidden", isLinkToMidi);
    if (isCdj) {
      const cdj = state.cdj || {};
      const followed = (cdj.players || []).find((p) => p.number === cdj.followed);
      setText(els.diagLabel1, "Deck");
      setText(els.diagLabel2, "Pitch");
      setText(els.diagLong, followed
        ? `${followed.number}${followed.master ? " · M" : ""}`
        : "--");
      setText(els.diagFast,
        followed && typeof followed.pitch_pct === "number"
          ? `${followed.pitch_pct > 0 ? "+" : ""}${followed.pitch_pct.toFixed(2)}%`
          : "--");
    } else if (isMidiToLink) {
      setText(els.diagLabel1, "MIDI 10s");
      setText(els.diagLabel2, "Fast 1.5s");
      setText(els.diagLong,
        typeof t.bpm_midi_long === "number" ? t.bpm_midi_long.toFixed(2) : "--.--");
      setText(els.diagFast,
        typeof t.bpm_midi_fast === "number" ? t.bpm_midi_fast.toFixed(2) : "--.--");
    }
    if (!isLinkToMidi) {
      setText(els.diagPhase, `${t.phase_error_ms > 0 ? "+" : ""}${t.phase_error_ms.toFixed(1)} ms`);
    }

    syncPhaseClock(t, performance.now());
    // State messages only re-anchor the phase clock; the phase loop does the painting,
    // so 10+ messages per second do not each produce a frame.
    if (phaseTimer === null) {
      paintPhase(phaseClock.anchorPhase);
    }
    startPhaseLoop();
    if (!t.is_playing) {
      els.brandDot.classList.remove("downbeat");
    }

    els.playStopBtn.classList.toggle("hidden", !isLinkToMidi);
    setText(els.playStopBtn, t.is_playing ? "Stop" : "Play");
    els.playStopBtn.classList.toggle("playing", Boolean(t.is_playing));
    setAttr(els.playStopBtn, "aria-pressed", String(Boolean(t.is_playing)));

    for (const btn of els.dirButtons) {
      btn.classList.toggle("active", btn.dataset.dir === t.direction);
    }
    const qRounded = Math.round(t.quantum * 10) / 10;
    for (const btn of els.quantumButtons) {
      btn.classList.toggle("active", Number(btn.dataset.quantum) === qRounded);
    }
    setSwitch(els.startStopToggle, t.start_stop_sync);
    els.clockThruBlock.classList.toggle("hidden", !isMidiToLink);
    setSwitch(els.clockThruToggle, t.clock_thru);
    els.roundBpmBlock.classList.toggle("hidden", !isMidiToLink);
    els.cdjBlock.classList.toggle("hidden", !isCdj);
    renderCdj(state.cdj);
    setSwitch(els.roundBpmToggle, t.round_bpm);
    midiOffsetCtl.sync(t.midi_offset_ms || 0);

    els.midiEmptyHint.classList.toggle("hidden", (state.available_midi_ports || []).length > 0);
    renderInputPortSelect(state);
    renderOutputPortList(state);
    renderAudioSync(state.audio_sync);
    renderDim(Number(state.display_dim_after_s) || 0);
  }

  function renderCdj(cdj) {
    if (!cdj) {
      return;
    }
    for (const btn of els.cdjFollowButtons) {
      btn.classList.toggle("active", Number(btn.dataset.cdjFollow) === Number(cdj.follow_player));
    }
    const players = (cdj.players || []).filter((p) => p.number !== cdj.device_number || !p.ip);
    if (cdj.error) {
      setPortStatus(els.cdjStatus, cdj.error, "wait");
    } else if (!cdj.enabled) {
      setPortStatus(els.cdjStatus, "Disabled in config", "off");
    } else if (!cdj.listening) {
      setPortStatus(els.cdjStatus, "Not listening", "off");
    } else {
      const where = cdj.interface_ip ? `${cdj.interface} ${cdj.interface_ip}` : cdj.interface;
      const vcdj = cdj.virtual_cdj_active ? ` · as #${cdj.device_number}` : "";
      setPortStatus(
        els.cdjStatus,
        `${players.length} device${players.length === 1 ? "" : "s"} · ${where}${vcdj}`,
        players.length > 0 ? "ok" : "wait"
      );
    }

    const sig = JSON.stringify([players, cdj.followed]);
    if (sig === lastCdjSignature) {
      return;
    }
    lastCdjSignature = sig;
    els.cdjPlayers.innerHTML = "";
    if (players.length === 0) {
      const empty = document.createElement("div");
      setClassName(empty, "control-sub");
      setText(empty, "No decks seen. Connect the network port to the CDJ switch.");
      els.cdjPlayers.appendChild(empty);
      return;
    }
    for (const p of players) {
      const row = document.createElement("div");
      setClassName(row, `d-cdj-player${p.number === cdj.followed ? " followed" : ""}`);
      const num = document.createElement("span");
      setClassName(num, "d-cdj-num");
      setText(num, p.number === 33 ? "MX" : String(p.number));
      const info = document.createElement("div");
      setClassName(info, "d-cdj-info");
      const bpm = document.createElement("strong");
      setText(bpm, typeof p.bpm === "number" ? `${p.bpm.toFixed(2)} BPM` : "-- BPM");
      const name = document.createElement("span");
      const pitch =
        typeof p.pitch_pct === "number"
          ? ` · ${p.pitch_pct > 0 ? "+" : ""}${p.pitch_pct.toFixed(2)}%`
          : "";
      setText(name, `${p.name || "Device"}${pitch}`);
      info.append(bpm, name);
      const tags = document.createElement("div");
      setClassName(tags, "d-cdj-tags");
      if (p.master) {
        addTag(tags, "tag-relay", "Master");
      }
      addTag(tags, p.playing ? "tag-active" : "tag-idle", p.playing ? "Play" : "Stop");
      row.append(num, info, tags);
      els.cdjPlayers.appendChild(row);
    }
  }

  function renderAudioSync(cv) {
    if (!cv) {
      return;
    }
    const enabled = Boolean(cv.enabled);
    setSwitch(els.cvEnableToggle, enabled);
    if (!enabled) {
      setText(els.cvStatusSub, "Disabled");
    } else if (cv.active) {
      setText(els.cvStatusSub, `Active · ${cv.attached_card || cv.card_match}`);
    } else {
      setText(els.cvStatusSub, "Not running");
    }
    // Only warn once the worker reports why it is not streaming (avoids a flash at startup).
    const problem = enabled && !cv.active && Boolean(cv.error);
    els.cvWarning.classList.toggle("hidden", !problem);
    if (problem) {
      const detail = cv.error;
      const looked = /^Sound card not found \(looked for (.*)\)$/.exec(detail);
      setText(els.cvWarningTitle, looked ? "No sound card found" : "CV output stopped");
      setText(els.cvWarningDetail, looked
        ? `Looked for ${looked[1]}. Plug it in, or pick another Output Device.`
        : detail);
    }
    const levelDb = Number(cv.level_db) || 0;
    setText(els.cvLevelReadout, `${levelDb} dB`);
    for (const btn of els.cvLevelButtons) {
      btn.classList.toggle("active", Number(btn.dataset.cvLevel) === levelDb);
    }
    for (const btn of els.cvPpqnButtons) {
      btn.classList.toggle("active", Number(btn.dataset.cvPpqn) === Number(cv.ppqn));
    }
    for (const btn of els.cvBipolarButtons) {
      btn.classList.toggle("active", (btn.dataset.cvBipolar === "true") === Boolean(cv.bipolar));
    }
    setSwitch(els.cvResetStopToggle, cv.reset_on_stop);
    cvOffsetCtl.sync(cv.offset_ms || 0);
    renderCvCards(cv);
  }

  // Output Device buttons: "Auto", each playback card present, then the
  // configured card when it is unplugged (so the choice stays visible).
  const MAX_CV_CARDS = 5;
  let lastCvCardsKey = "";
  function cvCardChoices(cv) {
    const wanted = String(cv.card_match || "auto").trim();
    const auto = wanted.toLowerCase() === "auto";
    const out = [{ label: "Auto", value: "auto", active: auto }];
    for (const card of Array.isArray(cv.cards) ? cv.cards : []) {
      const id = String(card.id || "");
      out.push({ label: id, value: id, active: !auto && id.toLowerCase() === wanted.toLowerCase() });
    }
    if (!auto && !out.some((c) => c.active)) {
      out.push({ label: wanted, value: wanted, active: true });
    }
    if (out.length > MAX_CV_CARDS) {
      const active = Math.max(0, out.findIndex((c) => c.active));
      if (active >= MAX_CV_CARDS) {
        [out[active], out[MAX_CV_CARDS - 1]] = [out[MAX_CV_CARDS - 1], out[active]];
      }
      out.length = MAX_CV_CARDS;
    }
    return out;
  }
  function renderCvCards(cv) {
    const choices = cvCardChoices(cv);
    const key = JSON.stringify(choices);
    if (key === lastCvCardsKey) return;
    lastCvCardsKey = key;
    els.cvCards.style.gridTemplateColumns = `repeat(${choices.length}, 1fr)`;
    els.cvCards.replaceChildren(...choices.map((c) => {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = c.active ? "seg-btn active" : "seg-btn";
      btn.dataset.cvCard = c.value;
      btn.textContent = c.label;
      btn.title = c.label;
      return btn;
    }));
  }

  function bindOffsetControl({ slider, readout, reset, minus, plus, send }) {
    let isDragging = false;
    let settleTimer = null;
    let lastSentAt = 0;

    function apply(rawValue, forceSend) {
      const snapped = snapHalfMs(Number(rawValue));
      slider.value = String(snapped);
      setText(readout, formatSignedMs(snapped));
      const now = Date.now();
      if (forceSend || now - lastSentAt >= OFFSET_THROTTLE_MS) {
        lastSentAt = now;
        send(snapped);
      }
    }
    function beginDrag() {
      isDragging = true;
      if (settleTimer !== null) {
        clearTimeout(settleTimer);
        settleTimer = null;
      }
    }
    function endDrag() {
      if (settleTimer !== null) {
        clearTimeout(settleTimer);
      }
      settleTimer = setTimeout(() => {
        isDragging = false;
        settleTimer = null;
      }, DRAG_SETTLE_MS);
    }

    slider.addEventListener("pointerdown", beginDrag);
    slider.addEventListener("pointerup", endDrag);
    slider.addEventListener("pointercancel", endDrag);
    slider.addEventListener("input", (event) => apply(event.target.value, false));
    slider.addEventListener("change", (event) => {
      apply(event.target.value, true);
      endDrag();
    });
    reset.addEventListener("click", () => {
      isDragging = false;
      apply(0, true);
    });
    for (const [btn, delta] of [
      [minus, -0.5],
      [plus, 0.5],
    ]) {
      btn.addEventListener("click", () => {
        beginDrag();
        apply(Number(slider.value) + delta, true);
        endDrag();
      });
    }
    return {
      sync(value) {
        if (!isDragging) {
          const snapped = String(snapHalfMs(value));
          if (slider.value !== snapped) {
            slider.value = snapped;
          }
          setText(readout, formatSignedMs(Number(snapped)));
        }
      },
    };
  }

  const midiOffsetCtl = bindOffsetControl({
    slider: els.offsetSlider,
    readout: els.offsetReadout,
    reset: els.offsetReset,
    minus: els.offsetMinus,
    plus: els.offsetPlus,
    send: (val) => sendCommand({ set_offset_ms: val }),
  });

  const cvOffsetCtl = bindOffsetControl({
    slider: els.cvOffsetSlider,
    readout: els.cvOffsetReadout,
    reset: els.cvOffsetReset,
    minus: els.cvOffsetMinus,
    plus: els.cvOffsetPlus,
    send: (val) => sendCommand({ set_audio_sync_offset_ms: val }),
  });

  // ------------------------------------------------- system (local only)

  async function refreshSystemControls() {
    let info = null;
    try {
      const resp = await fetch("/api/system", { cache: "no-store" });
      if (resp.ok) {
        info = await resp.json();
      }
    } catch (_err) {
      // Keep the previous state on transient errors.
      return;
    }
    const backlight = info && info.local ? info.backlight : null;
    const power = Boolean(info && info.local && info.power);
    els.brightnessBlock.classList.toggle("hidden", !backlight);
    els.powerBlock.classList.toggle("hidden", !power);
    els.systemUnavailable.classList.toggle("hidden", Boolean(backlight || power));
    hasBacklight = Boolean(backlight);
    els.dimBlock.classList.toggle("hidden", !backlight);
    dimmed = Boolean(backlight && info.dimmed);
    resetIdleTimer();
    if (backlight && !brightnessDragging && brightnessPending === null) {
      els.brightnessSlider.min = String(backlight.min);
      els.brightnessSlider.max = String(backlight.max);
      els.brightnessSlider.value = String(backlight.brightness);
      renderBrightnessReadout();
    }
  }

  function renderBrightnessReadout() {
    const max = Number(els.brightnessSlider.max) || 1;
    const value = Number(els.brightnessSlider.value) || 0;
    setText(els.brightnessReadout, `${Math.round((value / max) * 100)}%`);
  }

  async function postSystem(path, body) {
    const resp = await fetch(path, {
      method: "POST",
      cache: "no-store",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
    if (!resp.ok) {
      throw new Error(`HTTP ${resp.status}`);
    }
    return resp.json();
  }

  function flushBrightness() {
    brightnessTimer = null;
    if (brightnessPending === null) {
      return;
    }
    const value = brightnessPending;
    brightnessPending = null;
    postSystem("/api/system/brightness", { value }).catch(() => {
      void refreshSystemControls();
    });
  }

  function queueBrightness(value) {
    brightnessPending = value;
    if (!brightnessTimer) {
      brightnessTimer = setTimeout(flushBrightness, BRIGHTNESS_THROTTLE_MS);
    }
  }

  // ------------------------------------------------ host health (top bar)

  let statsBusy = false;

  async function refreshStats() {
    if (statsBusy || document.hidden) {
      return;
    }
    statsBusy = true;
    try {
      const resp = await fetch("/api/system/stats", { cache: "no-store" });
      renderStats(resp.ok ? await resp.json() : null);
    } catch (_err) {
      // Keep the last reading on transient errors.
    } finally {
      statsBusy = false;
    }
  }

  function renderStats(stats) {
    const cpu = stats && typeof stats.cpu_pct === "number" ? stats.cpu_pct : null;
    const temp = stats && typeof stats.temp_c === "number" ? stats.temp_c : null;
    const hasStats = Boolean(stats) && (stats.cpu_pct !== undefined || temp !== null);
    els.sysPill.classList.toggle("hidden", !hasStats);
    setText(els.cpuVal, cpu === null ? "CPU --%" : `CPU ${Math.round(cpu)}%`);
    setText(els.tempVal, temp === null ? "--°C" : `${Math.round(temp)}°C`);
    let level = "pill-neutral";
    if (temp !== null && temp >= TEMP_HOT_C) {
      level = "pill-offline";
    } else if ((temp !== null && temp >= TEMP_WARN_C) || (cpu !== null && cpu >= CPU_WARN_PCT)) {
      level = "pill-reconnecting";
    }
    els.sysPill.classList.remove("pill-neutral", "pill-reconnecting", "pill-offline");
    els.sysPill.classList.add(level);
    els.uvPill.classList.toggle("hidden", !(stats && stats.undervoltage === true));
    renderAp(stats ? stats.ap : null);
  }

  // AP pill: green with clients, grey when idle, red when the access point is down.
  function renderAp(ap) {
    els.apPill.classList.toggle("hidden", !ap);
    if (!ap) {
      return;
    }
    const clients = Number(ap.clients) || 0;
    let level = "pill-offline";
    if (!ap.active) {
      setText(els.apPill, "AP OFF");
    } else {
      setText(els.apPill, `AP ${clients}`);
      level = clients > 0 ? "pill-live" : "pill-neutral";
    }
    const where = ap.ssid ? ` "${ap.ssid}"${ap.channel ? ` ch ${ap.channel}` : ""}` : "";
    els.apPill.title = ap.active
      ? `WiFi access point${where}: ${clients} device${clients === 1 ? "" : "s"} connected`
      : "WiFi access point is not running";
    els.apPill.classList.remove("pill-neutral", "pill-live", "pill-offline");
    els.apPill.classList.add(level);
  }

  // ------------------------------------------------------ auto-dimming

  function formatDim(seconds) {
    if (seconds <= 0) {
      return "Off";
    }
    if (seconds % 60 === 0) {
      return `${seconds / 60} min`;
    }
    return `${seconds} s`;
  }

  function renderDim(seconds) {
    setText(els.dimReadout, formatDim(seconds));
    for (const btn of els.dimButtons) {
      btn.classList.toggle("active", Number(btn.dataset.dimAfter) === seconds);
    }
    if (seconds !== dimAfterS) {
      dimAfterS = seconds;
      resetIdleTimer();
    }
  }

  function resetIdleTimer() {
    if (idleTimer) {
      clearTimeout(idleTimer);
      idleTimer = null;
    }
    if (hasBacklight && dimAfterS > 0 && !dimmed) {
      idleTimer = setTimeout(dimDisplay, dimAfterS * 1000);
    }
  }

  function dimDisplay() {
    idleTimer = null;
    postSystem("/api/system/dim", { dimmed: true })
      .then((res) => {
        dimmed = Boolean(res && res.dimmed);
      })
      .catch(() => {
        resetIdleTimer();
      });
  }

  function wakeDisplay() {
    dimmed = false;
    postSystem("/api/system/dim", { dimmed: false })
      .catch(() => {})
      .finally(() => {
        void refreshSystemControls();
      });
  }

  // Any touch restarts the idle timer; the touch that wakes a dimmed display
  // only wakes it and never presses the control underneath.
  function onActivity(event) {
    if (dimmed) {
      swallowUntil = Date.now() + WAKE_SWALLOW_MS;
      wakeDisplay();
    }
    if (Date.now() < swallowUntil) {
      event.preventDefault();
      event.stopPropagation();
      return;
    }
    resetIdleTimer();
  }

  function swallowAfterWake(event) {
    if (Date.now() < swallowUntil) {
      event.preventDefault();
      event.stopPropagation();
    }
  }

  function showPowerStatus(text) {
    setText(els.powerStatus, text);
    els.powerStatus.classList.toggle("hidden", !text);
  }

  function disarmPower() {
    if (powerArmTimer) {
      clearTimeout(powerArmTimer);
      powerArmTimer = null;
    }
    powerArmed = null;
    for (const btn of els.powerButtons) {
      btn.classList.remove("armed");
      setText(btn, btn.dataset.powerAction === "reboot" ? "Reboot" : "Shut Down");
    }
  }

  async function triggerPower(action) {
    disarmPower();
    for (const btn of els.powerButtons) {
      btn.disabled = true;
    }
    try {
      await postSystem("/api/system/power", { action });
      setText(els.powerOverlayText,
        action === "reboot" ? "Rebooting tac•tus…" : "Shutting down tac•tus…");
      els.powerOverlay.classList.remove("hidden");
    } catch (_err) {
      showPowerStatus(
        action === "reboot" ? "Reboot failed. Check tactusd logs." : "Shut down failed. Check tactusd logs."
      );
    } finally {
      for (const btn of els.powerButtons) {
        btn.disabled = false;
      }
    }
  }

  // ------------------------------------------------------------- events

  for (const tab of els.tabs) {
    tab.addEventListener("click", () => showTab(tab.dataset.tab));
  }

  for (const btn of els.bpmStepButtons) {
    btn.addEventListener("click", () => {
      if (latestState && latestState.telemetry.direction === "link_to_midi") {
        const next = clampBpm(latestState.telemetry.bpm_link + Number(btn.dataset.bpmDelta));
        sendCommand({ set_link_tempo_manual: next });
      }
    });
  }

  els.playStopBtn.addEventListener("click", () => {
    if (latestState && latestState.telemetry.direction === "link_to_midi") {
      sendCommand({ set_link_playing: !latestState.telemetry.is_playing });
    }
  });

  els.resyncBtn.addEventListener("click", () => {
    if (!sendCommand("resync_downbeat")) {
      return;
    }
    els.resyncBtn.classList.add("confirmed");
    setText(els.resyncBtn, "Resync Sent");
    if (resyncTimer !== null) {
      clearTimeout(resyncTimer);
    }
    resyncTimer = setTimeout(() => {
      els.resyncBtn.classList.remove("confirmed");
      setText(els.resyncBtn, "Resync Downbeat");
      resyncTimer = null;
    }, 650);
  });

  for (const btn of els.dirButtons) {
    btn.addEventListener("click", () => sendCommand({ set_direction: btn.dataset.dir }));
  }
  for (const btn of els.quantumButtons) {
    btn.addEventListener("click", () => sendCommand({ set_quantum: Number(btn.dataset.quantum) }));
  }
  bindSwitch(els.startStopToggle, "set_start_stop_sync");
  bindSwitch(els.clockThruToggle, "set_clock_thru");
  bindSwitch(els.roundBpmToggle, "set_round_bpm");

  els.midiInSelect.addEventListener("change", () => {
    const outputs = latestState ? latestState.midi_output_matches || [] : [];
    sendMidiPorts(els.midiInSelect.value, outputs);
  });

  for (const btn of els.cdjFollowButtons) {
    btn.addEventListener("click", () =>
      sendCommand({ set_cdj_follow_player: Number(btn.dataset.cdjFollow) })
    );
  }

  bindSwitch(els.cvEnableToggle, "set_audio_sync_enabled");
  bindSwitch(els.cvResetStopToggle, "set_audio_sync_reset_on_stop");
  for (const btn of els.cvLevelButtons) {
    btn.addEventListener("click", () => sendCommand({ set_audio_sync_level_db: Number(btn.dataset.cvLevel) }));
  }
  for (const btn of els.cvPpqnButtons) {
    btn.addEventListener("click", () => sendCommand({ set_audio_sync_ppqn: Number(btn.dataset.cvPpqn) }));
  }
  els.cvCards.addEventListener("click", (event) => {
    const btn = event.target.closest("[data-cv-card]");
    if (btn) sendCommand({ set_audio_sync_card: btn.dataset.cvCard });
  });
  for (const btn of els.cvBipolarButtons) {
    btn.addEventListener("click", () =>
      sendCommand({ set_audio_sync_bipolar: btn.dataset.cvBipolar === "true" })
    );
  }

  els.brightnessSlider.addEventListener("pointerdown", () => {
    brightnessDragging = true;
  });
  els.brightnessSlider.addEventListener("input", () => {
    renderBrightnessReadout();
    queueBrightness(Number(els.brightnessSlider.value));
  });
  els.brightnessSlider.addEventListener("change", () => {
    brightnessDragging = false;
    queueBrightness(Number(els.brightnessSlider.value));
  });

  for (const btn of els.dimButtons) {
    btn.addEventListener("click", () =>
      sendCommand({ set_display_dim_after: Number(btn.dataset.dimAfter) })
    );
  }
  for (const type of ["pointerdown", "touchstart", "keydown"]) {
    document.addEventListener(type, onActivity, { capture: true, passive: false });
  }
  for (const type of ["pointerup", "touchend", "mousedown", "mouseup", "click", "input", "change"]) {
    document.addEventListener(type, swallowAfterWake, { capture: true, passive: false });
  }

  // Two-tap confirmation: the first tap arms the button for POWER_CONFIRM_MS.
  for (const btn of els.powerButtons) {
    btn.addEventListener("click", () => {
      const action = btn.dataset.powerAction;
      showPowerStatus("");
      if (powerArmed === action) {
        void triggerPower(action);
        return;
      }
      disarmPower();
      powerArmed = action;
      btn.classList.add("armed");
      setText(btn, action === "reboot" ? "Tap to Reboot" : "Tap to Shut Down");
      powerArmTimer = setTimeout(disarmPower, POWER_CONFIRM_MS);
    });
  }

  setInterval(() => {
    if (
      ws &&
      ws.readyState === WebSocket.OPEN &&
      lastMessageAt > 0 &&
      Date.now() - lastMessageAt > STALE_TIMEOUT_MS
    ) {
      closeSocketCleanly();
      scheduleReconnect(true);
    }
  }, WATCHDOG_INTERVAL_MS);

  let initialTab = "play";
  try {
    initialTab = window.sessionStorage.getItem(TAB_STORAGE_KEY) || "play";
  } catch (_err) {
    // Ignore storage restrictions.
  }
  setInterval(() => void refreshStats(), STATS_INTERVAL_MS);
  void refreshStats();

  rebuildBeatStrip(4);
  showTab(initialTab);
  connectWebSocket();
})();
