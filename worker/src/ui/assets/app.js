"use strict";

(() => {
  const MAX_LOGS = 1000;
  const IPC_TIMEOUT_MS = 30000;

  let nextReqId = 0;
  const pending = new Map();

  const state = {
    snapshot: null,
    snapshotReceivedAt: 0,
    logs: [],
    revealVpsToken: false,
    jobStatusFilter: "all",
    jobScriptFilter: "all",
    expandedErrors: new Set(),
    lastJobScriptsKey: "",
    lastRecentJobsRenderKey: "",
    logLevelFilter: "all",
    logSearch: "",
    configDirty: false,
    lastConfigRev: null,
    tokenVisible: false,
    lastToastMsg: "",
    expandedDirtyFields: new WeakSet(),
  };

  const $ = (id) => document.getElementById(id);

  // ---------- IPC Bridge ----------

  function sendCmd(cmd, params = {}) {
    const id = ++nextReqId;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        if (pending.delete(id)) {
          reject(new Error(`IPC command "${cmd}" timed out`));
        }
      }, IPC_TIMEOUT_MS);

      pending.set(id, {
        resolve: (val) => {
          clearTimeout(timer);
          resolve(val);
        },
        reject: (err) => {
          clearTimeout(timer);
          reject(err);
        },
      });

      if (window.ipc && typeof window.ipc.postMessage === "function") {
        window.ipc.postMessage(JSON.stringify({ id, cmd, ...params }));
      } else {
        clearTimeout(timer);
        pending.delete(id);
        resolve({ ok: false, toast: "IPC bridge unavailable" });
      }
    });
  }

  window.__vivyReply = function (reqId, result) {
    const entry = pending.get(reqId);
    if (!entry) return;
    pending.delete(reqId);
    entry.resolve(result || { ok: true });
  };

  window.__vivyPush = function (payload) {
    if (!payload) return;
    if (payload.snapshot) {
      applySnapshot(payload.snapshot);
    }
    if (payload.logs) {
      applyLogDelta(payload.logs);
    }
  };

  async function runAction(cmd, params = {}) {
    try {
      const res = await sendCmd(cmd, params);
      if (res && res.toast) {
        showToast(res.toast, res.ok ? "ok" : "err");
      }
      return res;
    } catch (err) {
      showToast(err && err.message ? err.message : "Action failed", "err");
      return { ok: false };
    }
  }

  // ---------- Toasts & Announcements ----------

  function showToast(message, tone = "ok") {
    const stack = $("toast-stack");
    const announcer = $("toast-announcer");
    if (!stack || !message) return;

    const toast = document.createElement("div");
    toast.className = "toast";
    toast.dataset.tone = tone;

    const textEl = document.createElement("span");
    textEl.textContent = message;

    const closeBtn = document.createElement("button");
    closeBtn.type = "button";
    closeBtn.className = "toast-close";
    closeBtn.setAttribute("aria-label", "Dismiss notification");
    closeBtn.textContent = "×";

    let dismissTimer = null;
    const removeToast = () => {
      clearTimeout(dismissTimer);
      if (toast.contains(document.activeElement)) {
        const next = toast.nextElementSibling || toast.previousElementSibling;
        if (next) {
          const btn = next.querySelector("button");
          if (btn) btn.focus();
        }
      }
      toast.remove();
    };

    closeBtn.addEventListener("click", removeToast);
    toast.addEventListener("mouseenter", () => clearTimeout(dismissTimer));
    toast.addEventListener("focusin", () => clearTimeout(dismissTimer));
    toast.addEventListener("mouseleave", () => scheduleRemove());
    toast.addEventListener("focusout", () => scheduleRemove());

    function scheduleRemove() {
      clearTimeout(dismissTimer);
      dismissTimer = setTimeout(removeToast, 4500);
    }

    toast.append(textEl, closeBtn);
    stack.append(toast);
    while (stack.children.length > 4) {
      stack.firstElementChild.remove();
    }
    scheduleRemove();

    if (announcer) {
      let spoken = message;
      if (spoken === state.lastToastMsg) {
        spoken += "\u00A0";
      }
      state.lastToastMsg = message;
      announcer.textContent = spoken;
    }
  }

  // ---------- Confirmation Dialog ----------

  function confirmModal(title, message, okLabel = "Confirm", danger = false) {
    const dialog = $("confirm-dialog");
    const titleEl = $("confirm-title");
    const msgEl = $("confirm-message");
    const okBtn = $("confirm-ok-btn");
    if (!dialog || typeof dialog.showModal !== "function") {
      return Promise.resolve(false);
    }

    titleEl.textContent = title;
    msgEl.textContent = message;
    okBtn.textContent = okLabel;
    okBtn.className = danger ? "btn btn-danger" : "btn btn-primary";
    dialog.returnValue = "";

    return new Promise((resolve) => {
      const onClose = () => {
        dialog.removeEventListener("close", onClose);
        const accepted = dialog.returnValue === "confirm";
        dialog.returnValue = "";
        resolve(accepted);
      };
      dialog.addEventListener("close", onClose);
      dialog.showModal();
    });
  }

  // ---------- Accessible Tabs ----------

  function initTabs() {
    const tablist = $("tablist");
    const tabs = Array.from(tablist.querySelectorAll('[role="tab"]'));

    function selectTab(targetTab, focusTab = false) {
      for (const tab of tabs) {
        const selected = tab === targetTab;
        tab.setAttribute("aria-selected", selected ? "true" : "false");
        tab.setAttribute("tabindex", selected ? "0" : "-1");
        const panelId = tab.getAttribute("aria-controls");
        const panel = panelId ? $(panelId) : null;
        if (panel) {
          panel.hidden = !selected;
        }
      }
      if (focusTab) {
        targetTab.focus();
      }
      if (typeof targetTab.scrollIntoView === "function") {
        targetTab.scrollIntoView({ block: "nearest", inline: "nearest" });
      }
    }

    tablist.addEventListener("click", (e) => {
      const tab = e.target.closest('[role="tab"]');
      if (tab) selectTab(tab, false);
    });

    tablist.addEventListener("keydown", (e) => {
      const current = document.activeElement;
      const idx = tabs.indexOf(current);
      if (idx === -1) return;

      let nextIdx = null;
      if (e.key === "ArrowRight") {
        nextIdx = (idx + 1) % tabs.length;
      } else if (e.key === "ArrowLeft") {
        nextIdx = (idx - 1 + tabs.length) % tabs.length;
      } else if (e.key === "Home") {
        nextIdx = 0;
      } else if (e.key === "End") {
        nextIdx = tabs.length - 1;
      }

      if (nextIdx !== null) {
        e.preventDefault();
        selectTab(tabs[nextIdx], true);
      }
    });
  }

  // ---------- Formatting Helpers ----------

  function formatDurationMs(ms) {
    const n = Number(ms) || 0;
    if (n >= 1000) {
      return `${(n / 1000).toFixed(1)}s`;
    }
    return `${Math.round(n)}ms`;
  }

  function formatUptime(secs) {
    const s = Math.max(0, Number(secs) || 0);
    const d = Math.floor(s / 86400);
    const h = Math.floor((s % 86400) / 3600);
    const m = Math.floor((s % 3600) / 60);
    const rem = s % 60;
    if (d > 0) return `${d}d ${h}h ${m}m`;
    if (h > 0) return `${h}h ${m}m ${rem}s`;
    if (m > 0) return `${m}m ${rem}s`;
    return `${rem}s`;
  }

  function maskSnippet(snippet) {
    if (!snippet) return "";
    return snippet
      .split("\n")
      .map((line) => {
        if (line.startsWith("VIVY_MUJOCO_REMOTE_TOKEN=")) {
          const val = line.slice("VIVY_MUJOCO_REMOTE_TOKEN=".length);
          const tail = val.length > 4 ? val.slice(-4) : "";
          return `VIVY_MUJOCO_REMOTE_TOKEN=••••••••••••${tail}`;
        }
        return line;
      })
      .join("\n");
  }

  function normalizeJobStatus(status, ok) {
    const s = String(status || "").toLowerCase();
    if (s === "ok" || s === "failed" || s === "timed_out") return s;
    return ok ? "ok" : "failed";
  }

  // ---------- Snapshot Rendering ----------

  function applySnapshot(snap) {
    state.snapshot = snap;
    state.snapshotReceivedAt = performance.now();

    renderHeader(snap);
    renderOverview(snap);
    renderActiveJobs(snap);
    renderRecentJobs(snap);
    syncConfigFromSnapshot(snap);
  }

  function renderHeader(snap) {
    const commitPart = snap.commit && snap.commit !== "dev" ? ` (${snap.commit.slice(0, 7)})` : "";
    $("hdr-version").textContent = `v${snap.version || "0.3.2"}${commitPart}`;
    $("hdr-uptime").textContent = `Uptime ${formatUptime(snap.uptime_secs)}`;

    const kind = String(snap.status_kind || "busy").toLowerCase();
    const pill = $("hdr-status-pill");
    pill.dataset.kind = kind;
    $("hdr-status-text").textContent = snap.status_text || "Unknown";

    const restartRequired = Boolean(snap.config && snap.config.restart_required);
    $("hdr-restart-badge").hidden = !restartRequired;
    $("tab-config-dot").hidden = !(restartRequired || state.configDirty);
  }

  function renderOverview(snap) {
    $("ov-status-text").textContent = snap.status_text || "—";
    const detailEl = $("ov-phase-detail");
    if (snap.phase_detail) {
      detailEl.textContent = snap.phase_detail;
      detailEl.hidden = false;
    } else {
      detailEl.textContent = "";
      detailEl.hidden = true;
    }

    $("tag-gpu").textContent = `GPU: ${snap.gpu || "Detecting…"}`;
    $("tag-renderer").textContent = `Renderer: ${snap.renderer || "—"}`;
    $("tag-encoder").textContent = `Encoder: ${snap.encoder || "—"}`;
    $("tag-mujoco").textContent = `MuJoCo: ${snap.mujoco_version || "—"}`;

    const m = snap.metrics || {};
    $("m-slots").textContent = `${m.active ?? 0} / ${m.max_concurrent ?? 0}`;
    $("m-slots-sub").textContent = `${m.queued ?? 0} queued · ${m.rejected ?? 0} rejected`;

    $("m-renders").textContent = String(m.completed ?? 0);
    $("m-renders-sub").textContent = `${m.failed ?? 0} failed · ${m.timed_out ?? 0} timed out`;

    const lat = m.latency || {};
    if (lat.max > 0) {
      $("m-latency").textContent = `${formatDurationMs(lat.p50)} / ${formatDurationMs(lat.p95)}`;
      $("m-latency-sub").textContent = `max ${formatDurationMs(lat.max)}`;
    } else {
      $("m-latency").textContent = "—";
      $("m-latency-sub").textContent = "No latency samples yet";
    }

    const pool = snap.hot_pool;
    if (snap.recycling_pool) {
      $("m-pool").textContent = "Recycling…";
      $("m-pool-sub").textContent = "Cold fallback active during warm";
    } else if (pool) {
      $("m-pool").textContent = `${pool.idle} idle · ${pool.busy} busy`;
      $("m-pool-sub").textContent = `${pool.spawning} spawning · ${pool.max_slots} max · ${pool.respawns} respawns`;
    } else {
      $("m-pool").textContent = "Cold fallback";
      $("m-pool-sub").textContent = "No warm Python pool active";
    }

    const errBox = $("ov-last-error-box");
    if (m.last_error) {
      $("ov-last-error-text").textContent = m.last_error;
      errBox.hidden = false;
    } else {
      $("ov-last-error-text").textContent = "";
      errBox.hidden = true;
    }

    const savedCfg = (snap.config && snap.config.saved) || {};
    $("opt-startup").checked = Boolean(snap.run_on_startup);
    $("opt-paused").checked = Boolean(snap.paused);
    $("opt-autoupdate").checked = Boolean(savedCfg.auto_update);
    $("opt-startmin").checked = Boolean(savedCfg.start_minimized);

    $("ov-endpoint").textContent = snap.endpoint || "—";
    $("ov-vps-snippet").textContent = state.revealVpsToken
      ? snap.vps_env_snippet || ""
      : maskSnippet(snap.vps_env_snippet || "");
    $("btn-reveal-env").textContent = state.revealVpsToken ? "Hide Token" : "Reveal Token";

    renderUpdatesCard(snap.update || {});

    const recycleBtn = $("btn-recycle-pool");
    recycleBtn.disabled = Boolean(snap.recycling_pool || snap.draining);
    recycleBtn.textContent = snap.recycling_pool ? "Recycling…" : "Recycle Pool";
  }

  function renderUpdatesCard(upd) {
    const status = String(upd.status || "unknown").toLowerCase();
    const badge = $("upd-badge");
    const detail = $("upd-detail");
    const checkBtn = $("btn-check-updates");
    const installBtn = $("btn-install-update");

    const verLabel = upd.available_version
      ? `v${upd.available_version}${upd.available_sha ? ` (${upd.available_sha})` : ""}`
      : upd.available_sha || "new build";

    badge.className = "badge";
    installBtn.hidden = true;
    checkBtn.disabled = false;

    if (status === "checking") {
      badge.classList.add("badge-teal");
      badge.textContent = "Checking…";
      detail.textContent = "Fetching release manifest from GitHub…";
      checkBtn.disabled = true;
    } else if (status === "up_to_date") {
      badge.classList.add("badge-green");
      badge.textContent = "Up to date";
      detail.textContent = "You are running the latest verified build.";
    } else if (status === "available") {
      badge.classList.add("badge-amber");
      badge.textContent = "Update available";
      detail.textContent = `Verified release ${verLabel} is ready to install.`;
      installBtn.hidden = false;
      installBtn.disabled = false;
    } else if (status === "installing") {
      badge.classList.add("badge-teal");
      badge.textContent = "Installing…";
      detail.textContent = "Downloading, verifying SHA-256, and preparing relaunch…";
      checkBtn.disabled = true;
      installBtn.hidden = false;
      installBtn.disabled = true;
    } else if (status === "failed") {
      badge.classList.add("badge-red");
      badge.textContent = "Check failed";
      detail.textContent = "Could not fetch or verify release update. Check Logs for details.";
    } else {
      badge.classList.add("badge-muted");
      badge.textContent = "Not checked";
      detail.textContent = "Pull-only GitHub Release check with SHA-256 verification.";
    }
  }

  // ---------- Jobs Tab ----------

  let activeJobsTimer = null;

  function syncActiveJobsTimer() {
    const hasActive =
      state.snapshot &&
      Array.isArray(state.snapshot.active_jobs) &&
      state.snapshot.active_jobs.length > 0;
    const shouldRun = Boolean(hasActive && !document.hidden);
    if (shouldRun && activeJobsTimer === null) {
      activeJobsTimer = setInterval(tickActiveJobs, 100);
    } else if (!shouldRun && activeJobsTimer !== null) {
      clearInterval(activeJobsTimer);
      activeJobsTimer = null;
    }
  }

  function renderActiveJobs(snap) {
    const jobs = Array.isArray(snap.active_jobs) ? snap.active_jobs : [];
    const badge = $("tab-jobs-count");
    badge.textContent = String(jobs.length);
    badge.hidden = jobs.length === 0;

    $("active-jobs-summary").textContent = `${jobs.length} active`;
    const list = $("active-jobs-list");
    const empty = $("active-jobs-empty");
    list.replaceChildren();

    if (jobs.length === 0) {
      empty.hidden = false;
      syncActiveJobsTimer();
      return;
    }
    empty.hidden = true;

    for (const job of jobs) {
      const card = document.createElement("article");
      card.className = "active-job-card";
      card.dataset.baseElapsedMs = String(job.elapsed_ms || 0);
      card.dataset.timeoutSecs = String(job.timeout_secs || 60);

      const top = document.createElement("div");
      top.className = "active-job-top";

      const scriptEl = document.createElement("span");
      scriptEl.className = "active-job-script mono";
      scriptEl.textContent = job.script || "render.py";

      const backendEl = document.createElement("span");
      backendEl.className = job.backend === "hot_pool" ? "badge badge-teal" : "badge badge-muted";
      backendEl.textContent = job.backend || "unknown";
      top.append(scriptEl, backendEl);

      const meta = document.createElement("div");
      meta.className = "active-job-meta";

      const reqEl = document.createElement("span");
      reqEl.className = "mono";
      reqEl.textContent = `req=${job.request_id || "—"}`;

      const timerEl = document.createElement("span");
      timerEl.className = "tabular js-active-elapsed";
      const timeoutMs = Math.max(1000, (Number(job.timeout_secs) || 60) * 1000);
      timerEl.textContent = `${formatDurationMs(job.elapsed_ms)} / ${job.timeout_secs}s`;
      meta.append(reqEl, timerEl);

      const progress = document.createElement("progress");
      progress.className = "job-progress js-active-progress";
      progress.max = timeoutMs;
      progress.value = Math.min(timeoutMs, Number(job.elapsed_ms) || 0);

      const started = document.createElement("div");
      started.className = "active-job-meta";
      const startLbl = document.createElement("span");
      startLbl.textContent = `Started ${job.started_at_label || "—"}`;
      started.append(startLbl);

      card.append(top, meta, progress, started);
      list.append(card);
    }

    syncActiveJobsTimer();
  }

  function tickActiveJobs() {
    if (!state.snapshot) return;
    const cards = $("active-jobs-list").children;
    if (!cards.length) return;

    const delta = Math.max(0, performance.now() - state.snapshotReceivedAt);
    for (const card of cards) {
      const base = Number(card.dataset.baseElapsedMs) || 0;
      const timeoutSecs = Number(card.dataset.timeoutSecs) || 60;
      const timeoutMs = Math.max(1000, timeoutSecs * 1000);
      const current = base + delta;

      const timerEl = card.querySelector(".js-active-elapsed");
      if (timerEl) {
        timerEl.textContent = `${formatDurationMs(current)} / ${timeoutSecs}s`;
      }
      const prog = card.querySelector(".js-active-progress");
      if (prog) {
        prog.value = Math.min(timeoutMs, current);
      }
    }
  }

  function renderRecentJobs(snap) {
    const jobs = Array.isArray(snap.recent_jobs) ? snap.recent_jobs : [];
    const select = $("job-script-filter");
    const prevScript = state.jobScriptFilter;

    const scripts = Array.from(new Set(jobs.map((j) => j.script).filter(Boolean))).sort();
    const scriptsKey = JSON.stringify(scripts);
    if (scriptsKey !== state.lastJobScriptsKey) {
      state.lastJobScriptsKey = scriptsKey;
      select.replaceChildren();
      const allOpt = document.createElement("option");
      allOpt.value = "all";
      allOpt.textContent = "All scripts";
      select.append(allOpt);
      for (const sc of scripts) {
        const opt = document.createElement("option");
        opt.value = sc;
        opt.textContent = sc;
        select.append(opt);
      }
      if (prevScript !== "all" && scripts.includes(prevScript)) {
        select.value = prevScript;
      } else {
        state.jobScriptFilter = "all";
        select.value = "all";
      }
    }

    const renderKey = JSON.stringify([
      jobs,
      state.jobStatusFilter,
      state.jobScriptFilter,
      Array.from(state.expandedErrors).sort(),
    ]);
    if (renderKey === state.lastRecentJobsRenderKey) {
      return;
    }
    state.lastRecentJobsRenderKey = renderKey;

    const filtered = jobs.filter((job) => {
      const st = normalizeJobStatus(job.status, job.ok);
      if (state.jobStatusFilter !== "all" && st !== state.jobStatusFilter) return false;
      if (state.jobScriptFilter !== "all" && job.script !== state.jobScriptFilter) return false;
      return true;
    });

    $("recent-jobs-count").textContent = `${filtered.length} shown (${jobs.length} total)`;
    const tbody = $("recent-jobs-tbody");
    const empty = $("recent-jobs-empty");
    tbody.replaceChildren();

    if (filtered.length === 0) {
      empty.hidden = false;
      return;
    }
    empty.hidden = true;

    for (const job of filtered) {
      const st = normalizeJobStatus(job.status, job.ok);
      const jobKey = `${job.request_id || ""}|${job.finished_at || ""}|${job.script || ""}`;
      const tr = document.createElement("tr");

      const tdStatus = document.createElement("td");
      tdStatus.dataset.label = "Status";
      const badge = document.createElement("span");
      if (st === "ok") {
        badge.className = "badge badge-green";
        badge.textContent = "Ok";
      } else if (st === "timed_out") {
        badge.className = "badge badge-amber";
        badge.textContent = "Timed Out";
      } else {
        badge.className = "badge badge-red";
        badge.textContent = "Failed";
      }
      tdStatus.append(badge);

      const tdScript = document.createElement("td");
      tdScript.dataset.label = "Script";
      tdScript.className = "mono";
      tdScript.textContent = job.script || "—";

      const tdReq = document.createElement("td");
      tdReq.dataset.label = "Request ID";
      tdReq.className = "mono";
      tdReq.textContent = job.request_id || "—";

      const tdDur = document.createElement("td");
      tdDur.dataset.label = "Duration";
      tdDur.className = "tabular";
      tdDur.textContent = formatDurationMs(job.elapsed_ms);

      const tdOut = document.createElement("td");
      tdOut.dataset.label = "Outputs";
      tdOut.className = "tabular";
      tdOut.textContent = String(job.output_files ?? 0);

      const tdBack = document.createElement("td");
      tdBack.dataset.label = "Backend";
      tdBack.textContent = job.backend || "—";

      const tdTime = document.createElement("td");
      tdTime.dataset.label = "Finished";
      tdTime.className = "tabular";
      tdTime.textContent = job.finished_at || "—";

      const tdDet = document.createElement("td");
      tdDet.dataset.label = "Details";
      if (job.error) {
        const expanded = state.expandedErrors.has(jobKey);
        const btn = document.createElement("button");
        btn.type = "button";
        btn.className = "btn btn-secondary btn-sm";
        btn.setAttribute("aria-expanded", expanded ? "true" : "false");
        btn.textContent = expanded ? "Hide error" : "View error";
        btn.addEventListener("click", () => {
          if (state.expandedErrors.has(jobKey)) {
            state.expandedErrors.delete(jobKey);
          } else {
            state.expandedErrors.add(jobKey);
          }
          renderRecentJobs(state.snapshot);
        });
        tdDet.append(btn);
      } else {
        tdDet.textContent = "—";
      }

      tr.append(tdStatus, tdScript, tdReq, tdDur, tdOut, tdBack, tdTime, tdDet);
      tbody.append(tr);

      if (job.error && state.expandedErrors.has(jobKey)) {
        const errTr = document.createElement("tr");
        errTr.className = "job-error-row";
        const errTd = document.createElement("td");
        errTd.colSpan = 8;
        errTd.className = "mono";
        errTd.textContent = job.error;
        errTr.append(errTd);
        tbody.append(errTr);
      }
    }
  }

  // ---------- Logs Tab ----------

  function createLogRow(entry) {
    const row = document.createElement("div");
    row.className = "log-row";

    const tsEl = document.createElement("span");
    tsEl.className = "log-ts tabular";
    const fullTs = String(entry.ts || "");
    tsEl.textContent = fullTs.length > 10 ? fullTs.slice(11) : fullTs || "—";
    tsEl.title = fullTs;

    const lvl = String(entry.level || "INFO").toUpperCase();
    const lvlEl = document.createElement("span");
    lvlEl.className = `log-lvl log-lvl-${lvl}`;
    lvlEl.textContent = `[${lvl}]`;

    const msgEl = document.createElement("span");
    appendHighlightedMessage(msgEl, String(entry.msg || ""));

    row.append(tsEl, lvlEl, msgEl);
    return row;
  }

  function applyLogDelta(delta) {
    if (delta.reset) {
      state.logs = [];
    }
    const entries = Array.isArray(delta.entries) ? delta.entries : [];
    if (!entries.length && !delta.reset) return;

    for (const entry of entries) {
      state.logs.push(entry);
    }
    if (state.logs.length > MAX_LOGS) {
      state.logs.splice(0, state.logs.length - MAX_LOGS);
    }

    if (delta.reset || state.logLevelFilter !== "all" || state.logSearch.trim() !== "") {
      renderLogs();
      return;
    }

    const viewer = $("log-viewer");
    const autoScroll = $("log-autoscroll").checked;
    const emptyNote = viewer.querySelector(".empty-note");
    if (emptyNote) emptyNote.remove();

    const frag = document.createDocumentFragment();
    for (const entry of entries) {
      frag.append(createLogRow(entry));
    }
    viewer.append(frag);

    while (viewer.children.length > MAX_LOGS) {
      viewer.firstElementChild.remove();
    }
    if (viewer.children.length === 0) {
      renderLogs();
      return;
    }

    $("log-count").textContent = `${state.logs.length} lines`;
    if (autoScroll) {
      viewer.scrollTop = viewer.scrollHeight;
    }
  }

  function filteredLogs() {
    const q = state.logSearch.trim().toLowerCase();
    return state.logs.filter((entry) => {
      const lvl = String(entry.level || "INFO").toUpperCase();
      const msg = String(entry.msg || "");
      if (state.logLevelFilter === "PY") {
        if (!msg.startsWith("[py]") && lvl !== "PY") return false;
      } else if (state.logLevelFilter !== "all") {
        if (lvl !== state.logLevelFilter) return false;
      }
      if (q) {
        const hay = `${entry.ts || ""} ${lvl} ${msg}`.toLowerCase();
        if (!hay.includes(q)) return false;
      }
      return true;
    });
  }

  function appendHighlightedMessage(container, msg) {
    const regex = /\[req=[^\]]+\]/g;
    let lastIdx = 0;
    let match;
    while ((match = regex.exec(msg)) !== null) {
      if (match.index > lastIdx) {
        container.append(document.createTextNode(msg.slice(lastIdx, match.index)));
      }
      const tag = document.createElement("span");
      tag.className = "log-req-tag";
      tag.textContent = match[0];
      container.append(tag);
      lastIdx = regex.lastIndex;
    }
    if (lastIdx < msg.length) {
      container.append(document.createTextNode(msg.slice(lastIdx)));
    }
  }

  function renderLogs() {
    const viewer = $("log-viewer");
    const autoScroll = $("log-autoscroll").checked;
    const rows = filteredLogs();
    $("log-count").textContent = `${rows.length} lines`;

    const frag = document.createDocumentFragment();
    if (rows.length === 0) {
      const empty = document.createElement("p");
      empty.className = "empty-note";
      empty.textContent = "No matching log entries.";
      frag.append(empty);
    } else {
      for (const entry of rows) {
        frag.append(createLogRow(entry));
      }
    }

    viewer.replaceChildren(frag);
    if (autoScroll) {
      viewer.scrollTop = viewer.scrollHeight;
    }
  }

  // ---------- Config Form & Validation ----------

  function setCustomFieldValidators() {
    const hostEl = $("cfg-host");
    const tokenEl = $("cfg-token");
    const pyEl = $("cfg-python");
    const ffEl = $("cfg-ffmpeg");

    hostEl.setCustomValidity(hostEl.value.trim() ? "" : "Host cannot be empty.");
    tokenEl.setCustomValidity(
      tokenEl.value.trim().length >= 16
        ? ""
        : "Token must be at least 16 non-whitespace characters."
    );

    const hasCtrl = (s) => /[\x00-\x1f\x7f]/.test(s);
    pyEl.setCustomValidity(hasCtrl(pyEl.value) ? "Control characters are not allowed." : "");
    ffEl.setCustomValidity(hasCtrl(ffEl.value) ? "Control characters are not allowed." : "");
  }

  function syncConfigFromSnapshot(snap, force = false) {
    if (!snap || !snap.config || !snap.config.saved) return;
    const rev = snap.config.config_rev;
    if (!force && rev !== undefined && rev !== null && rev === state.lastConfigRev) {
      return;
    }
    if (state.configDirty && !force) {
      updateStickyBar();
      return;
    }
    if (rev !== undefined && rev !== null) {
      state.lastConfigRev = rev;
    }

    const cfg = snap.config.saved;
    $("cfg-host").value = cfg.host ?? "";
    $("cfg-port").value = cfg.port ?? 8765;
    $("cfg-token").value = cfg.token ?? "";
    $("cfg-max-concurrent").value = cfg.max_concurrent ?? 2;
    $("cfg-timeout").value = cfg.timeout_secs ?? 60;
    $("cfg-python").value = cfg.python_override ?? "";
    $("cfg-ffmpeg").value = cfg.ffmpeg_override ?? "";
    $("cfg-auto-update").checked = Boolean(cfg.auto_update);
    $("cfg-start-minimized").checked = Boolean(cfg.start_minimized);

    setCustomFieldValidators();
    document
      .querySelectorAll("#config-form input")
      .forEach((el) => syncAriaField(el, false));
    updateStickyBar();
  }

  function readConfigForm() {
    return {
      host: $("cfg-host").value.trim(),
      port: Number.parseInt($("cfg-port").value, 10) || 0,
      token: $("cfg-token").value.trim(),
      max_concurrent: Number.parseInt($("cfg-max-concurrent").value, 10) || 0,
      timeout_secs: Number.parseInt($("cfg-timeout").value, 10) || 0,
      python_override: $("cfg-python").value.trim(),
      ffmpeg_override: $("cfg-ffmpeg").value.trim(),
      auto_update: $("cfg-auto-update").checked,
      start_minimized: $("cfg-start-minimized").checked,
    };
  }

  function updateStickyBar() {
    const bar = $("config-sticky-bar");
    const stateEl = $("cfg-bar-state");
    const discardBtn = $("btn-cfg-discard");
    const restartReq = Boolean(
      state.snapshot && state.snapshot.config && state.snapshot.config.restart_required
    );

    bar.dataset.dirty = state.configDirty ? "true" : "false";
    bar.dataset.restart = restartReq ? "true" : "false";
    discardBtn.disabled = !state.configDirty;
    $("tab-config-dot").hidden = !(state.configDirty || restartReq);

    if (state.configDirty && restartReq) {
      stateEl.textContent = "Unsaved edits + worker restart pending for previous save.";
    } else if (state.configDirty) {
      stateEl.textContent = "You have unsaved configuration changes.";
    } else if (restartReq) {
      stateEl.textContent = "Saved config differs from running server — restart worker to apply.";
    } else {
      stateEl.textContent = "Saved configuration matches disk.";
    }
  }

  // Accessible :user-invalid + ARIA synchronization
  let formAnnounceTimer = null;
  let lastAnnouncedEl = null;

  function linkError(el, shown) {
    const errorId = el.dataset.error;
    if (!errorId) return;
    const ids = (el.getAttribute("aria-describedby") || "")
      .split(/\s+/)
      .filter((id) => id && id !== errorId);
    if (shown) ids.push(errorId);
    if (ids.length) el.setAttribute("aria-describedby", ids.join(" "));
    else el.removeAttribute("aria-describedby");
  }

  function syncAriaField(el, announce = false) {
    if (!el || !el.matches || !el.matches("input, select, textarea")) return;
    const supportsUserInvalid = CSS.supports("selector(:user-invalid)");
    const invalid = supportsUserInvalid
      ? el.matches(":user-invalid")
      : el.classList.contains("user-invalid-fallback");

    if (invalid) {
      el.setAttribute("aria-invalid", "true");
      linkError(el, true);
      if (announce) {
        const errNode = $(el.dataset.error);
        const announcer = $("form-announcer");
        if (errNode && announcer) {
          clearTimeout(formAnnounceTimer);
          announcer.textContent = "";
          lastAnnouncedEl = el;
          const label = el.labels && el.labels[0] ? `${el.labels[0].textContent}: ` : "";
          formAnnounceTimer = setTimeout(() => {
            announcer.textContent = label + errNode.textContent.trim();
          }, 350);
        }
      }
    } else {
      el.setAttribute("aria-invalid", "false");
      linkError(el, false);
      if (lastAnnouncedEl === el) {
        clearTimeout(formAnnounceTimer);
        $("form-announcer").textContent = "";
      }
    }
  }

  function initConfigValidation() {
    const form = $("config-form");
    const supportsUserInvalid = CSS.supports("selector(:user-invalid)");
    const interactionState = new WeakMap();

    form.querySelectorAll("input").forEach((el) => {
      el.setAttribute("aria-invalid", "false");
    });

    form.addEventListener("input", (e) => {
      state.configDirty = true;
      setCustomFieldValidators();
      if (!supportsUserInvalid && e.target.checkValidity) {
        const st = interactionState.get(e.target) || { interacted: false, blurred: false };
        st.interacted = true;
        interactionState.set(e.target, st);
        if (st.blurred) {
          e.target.classList.toggle("user-invalid-fallback", !e.target.validity.valid);
        }
      }
      syncAriaField(e.target, false);
      updateStickyBar();
    });

    form.addEventListener("change", (e) => {
      state.configDirty = true;
      setCustomFieldValidators();
      syncAriaField(e.target, true);
      updateStickyBar();
    });

    form.addEventListener(
      "blur",
      (e) => {
        setCustomFieldValidators();
        if (!supportsUserInvalid && e.target.checkValidity) {
          const st = interactionState.get(e.target) || { interacted: false, blurred: false };
          st.blurred = true;
          interactionState.set(e.target, st);
          if (st.interacted) {
            e.target.classList.toggle("user-invalid-fallback", !e.target.validity.valid);
          }
        }
        syncAriaField(e.target, true);
      },
      true
    );

    form.addEventListener(
      "invalid",
      (e) => {
        if (!supportsUserInvalid) {
          e.target.classList.add("user-invalid-fallback");
        }
        syncAriaField(e.target, false);
      },
      true
    );
  }

  async function submitConfig(restart) {
    const form = $("config-form");
    setCustomFieldValidators();
    if (!form.checkValidity()) {
      const firstInvalid = form.querySelector(":invalid");
      if (firstInvalid) {
        firstInvalid.classList.toggle(
          "user-invalid-fallback",
          !CSS.supports("selector(:user-invalid)")
        );
        syncAriaField(firstInvalid, true);
        firstInvalid.focus();
      }
      form.reportValidity();
      return;
    }

    const config = readConfigForm();
    const res = await runAction("save_config", { config, restart });
    if (res && res.ok) {
      state.configDirty = false;
      if (state.snapshot && state.snapshot.config) {
        state.snapshot.config.saved = config;
        if (res.payload && typeof res.payload.restart_required === "boolean") {
          state.snapshot.config.restart_required = res.payload.restart_required;
        }
      }
      syncConfigFromSnapshot(state.snapshot, true);
      if (state.snapshot) renderHeader(state.snapshot);
    }
  }

  // ---------- Event Wiring ----------

  function bindOverviewActions() {
    $("opt-startup").addEventListener("change", async (e) => {
      const enabled = e.target.checked;
      const res = await runAction("set_run_on_startup", { enabled });
      if (!res.ok) e.target.checked = !enabled;
    });

    $("opt-paused").addEventListener("change", async (e) => {
      const paused = e.target.checked;
      const res = await runAction("set_paused", { paused });
      if (!res.ok) e.target.checked = !paused;
    });

    async function saveLiveConfigToggle(key, nextValue, checkbox) {
      if (!state.snapshot || !state.snapshot.config || !state.snapshot.config.saved) {
        checkbox.checked = !nextValue;
        return;
      }
      const prevValue = Boolean(state.snapshot.config.saved[key]);
      state.snapshot.config.saved[key] = nextValue;
      const nextCfg = { ...state.snapshot.config.saved };
      const res = await runAction("save_config", { config: nextCfg, restart: false });
      if (res && res.ok) {
        if (!state.configDirty) {
          syncConfigFromSnapshot(state.snapshot, true);
        }
      } else {
        state.snapshot.config.saved[key] = prevValue;
        checkbox.checked = prevValue;
      }
    }

    $("opt-autoupdate").addEventListener("change", (e) => {
      saveLiveConfigToggle("auto_update", e.target.checked, e.target);
    });

    $("opt-startmin").addEventListener("change", (e) => {
      saveLiveConfigToggle("start_minimized", e.target.checked, e.target);
    });

    $("btn-reveal-env").addEventListener("click", () => {
      state.revealVpsToken = !state.revealVpsToken;
      if (state.snapshot) renderOverview(state.snapshot);
    });

    $("btn-copy-env").addEventListener("click", () => runAction("copy_vps_env"));
    $("btn-copy-endpoint").addEventListener("click", () => runAction("copy_endpoint"));

    $("btn-check-updates").addEventListener("click", async () => {
      renderUpdatesCard({ status: "checking" });
      await runAction("check_updates");
    });

    $("btn-install-update").addEventListener("click", async () => {
      const ok = await confirmModal(
        "Install Worker Update?",
        "This will download, SHA-256 verify, drain active renders, and relaunch Vivy Worker.",
        "Install & Relaunch"
      );
      if (ok) await runAction("install_update");
    });

    $("btn-recycle-pool").addEventListener("click", () => runAction("recycle_hot_pool"));
    $("btn-open-data").addEventListener("click", () => runAction("open_path", { kind: "data_dir" }));
    $("btn-open-logs").addEventListener("click", () => runAction("open_path", { kind: "log_file" }));
    $("btn-open-config").addEventListener("click", () => runAction("open_path", { kind: "config_file" }));

    $("btn-restart-worker").addEventListener("click", async () => {
      const ok = await confirmModal(
        "Restart Worker?",
        "Active renders will drain gracefully (up to 20s) before Vivy Worker relaunches.",
        "Restart Worker"
      );
      if (ok) await runAction("restart_worker");
    });

    $("btn-quit-worker").addEventListener("click", async () => {
      const ok = await confirmModal(
        "Quit Vivy Worker?",
        "Renders will fall back to your VPS until you launch Vivy Worker again.",
        "Quit Worker",
        true
      );
      if (ok) await runAction("quit_worker");
    });
  }

  function bindJobsActions() {
    document.querySelectorAll("[data-job-status]").forEach((btn) => {
      btn.addEventListener("click", () => {
        state.jobStatusFilter = btn.dataset.jobStatus || "all";
        document.querySelectorAll("[data-job-status]").forEach((b) => {
          b.setAttribute("aria-pressed", b === btn ? "true" : "false");
        });
        if (state.snapshot) renderRecentJobs(state.snapshot);
      });
    });

    $("job-script-filter").addEventListener("change", (e) => {
      state.jobScriptFilter = e.target.value || "all";
      if (state.snapshot) renderRecentJobs(state.snapshot);
    });
  }

  function bindLogsActions() {
    document.querySelectorAll("[data-log-level]").forEach((btn) => {
      btn.addEventListener("click", () => {
        state.logLevelFilter = btn.dataset.logLevel || "all";
        document.querySelectorAll("[data-log-level]").forEach((b) => {
          b.setAttribute("aria-pressed", b === btn ? "true" : "false");
        });
        renderLogs();
      });
    });

    $("log-search").addEventListener("input", (e) => {
      state.logSearch = e.target.value || "";
      renderLogs();
    });

    $("log-autoscroll").addEventListener("change", () => {
      if ($("log-autoscroll").checked) {
        const viewer = $("log-viewer");
        viewer.scrollTop = viewer.scrollHeight;
      }
    });

    $("btn-log-clear").addEventListener("click", async () => {
      const res = await runAction("clear_log_view");
      if (res.ok) {
        state.logs = [];
        renderLogs();
      }
    });

    $("btn-log-copy").addEventListener("click", () => {
      const lines = filteredLogs()
        .map((e) => `[${e.ts || ""}] [${e.level || "INFO"}] ${e.msg || ""}`)
        .join("\n");
      if (!lines) {
        showToast("No filtered log lines to copy", "err");
        return;
      }
      runAction("copy_text", { text: lines, label: "Filtered logs" });
    });

    $("btn-log-open").addEventListener("click", () => {
      runAction("open_path", { kind: "log_file" });
    });
  }

  function bindConfigActions() {
    $("btn-detect-tailscale").addEventListener("click", async () => {
      const btn = $("btn-detect-tailscale");
      btn.disabled = true;
      try {
        const res = await runAction("detect_tailscale_ip");
        if (res.ok && res.payload && res.payload.ip) {
          $("cfg-host").value = res.payload.ip;
          state.configDirty = true;
          setCustomFieldValidators();
          syncAriaField($("cfg-host"), false);
          updateStickyBar();
        }
      } finally {
        btn.disabled = false;
      }
    });

    $("btn-token-toggle").addEventListener("click", () => {
      state.tokenVisible = !state.tokenVisible;
      $("cfg-token").type = state.tokenVisible ? "text" : "password";
      $("btn-token-toggle").textContent = state.tokenVisible ? "Hide" : "Show";
    });

    $("btn-token-copy").addEventListener("click", () => {
      const tok = $("cfg-token").value.trim();
      if (!tok) {
        showToast("Token is empty", "err");
        return;
      }
      runAction("copy_text", { text: tok, label: "Worker token" });
    });

    $("btn-token-regen").addEventListener("click", async () => {
      const ok = await confirmModal(
        "Regenerate Bearer Token?",
        "After saving and restarting, you must update VIVY_MUJOCO_REMOTE_TOKEN on your VPS.",
        "Regenerate Token",
        true
      );
      if (!ok) return;
      const res = await runAction("generate_token");
      if (res.ok && res.payload && res.payload.token) {
        $("cfg-token").value = res.payload.token;
        state.configDirty = true;
        setCustomFieldValidators();
        syncAriaField($("cfg-token"), false);
        updateStickyBar();
      }
    });

    $("btn-cfg-discard").addEventListener("click", () => {
      state.configDirty = false;
      $("config-form").reset();
      document.querySelectorAll("#config-form input").forEach((el) => {
        el.classList.remove("user-invalid-fallback", "user-valid-fallback");
        el.setAttribute("aria-invalid", "false");
        linkError(el, false);
      });
      syncConfigFromSnapshot(state.snapshot, true);
      showToast("Discarded unsaved edits", "ok");
    });

    $("config-form").addEventListener("submit", (e) => {
      e.preventDefault();
      submitConfig(false);
    });

    $("btn-cfg-save-restart").addEventListener("click", () => {
      submitConfig(true);
    });
  }

  // ---------- Bootstrap ----------

  document.addEventListener("visibilitychange", syncActiveJobsTimer);

  document.addEventListener("DOMContentLoaded", () => {
    initTabs();
    initConfigValidation();
    bindOverviewActions();
    bindJobsActions();
    bindLogsActions();
    bindConfigActions();

    runAction("ready").then((res) => {
      if (res && res.ok && res.payload) {
        window.__vivyPush(res.payload);
      }
    });
  });
})();
