// AutoRunners desktop GUI frontend.
// All service calls go through Tauri commands (Rust side re-discovers the endpoint
// and bearer token like the CLI does); the token never enters the webview.
// Command names below must match the Rust fn names exactly.

const tauriInvoke =
  (window.__TAURI__ && (window.__TAURI__.core?.invoke || window.__TAURI__.invoke)) ||
  window.__TAURI__?.tauri?.invoke ||
  null;

async function call(cmd, args = {}) {
  if (!tauriInvoke) {
    throw new Error("This page needs the desktop shell. Open autorunners-gui.exe to control the service.");
  }
  return tauriInvoke(cmd, args);
}

const $ = (id) => document.getElementById(id);
const esc = (s) =>
  String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));

function fmtMB(mb) {
  if (mb == null || !Number.isFinite(mb)) return "…";
  if (mb >= 1024) return (mb / 1024).toFixed(1) + " GB";
  return Math.round(mb) + " MB";
}
function fmtTime(iso) {
  if (!iso) return "…";
  const d = new Date(iso);
  return Number.isNaN(d.getTime()) ? String(iso) : d.toLocaleString();
}
function fmtDur(s) {
  if (s == null) return "…";
  return s >= 60 ? (s / 60).toFixed(1) + " min" : Math.round(s) + " s";
}

let bannerTimer = null;
function showBanner(msg) {
  const b = $("banner");
  b.textContent = msg;
  b.hidden = false;
  clearTimeout(bannerTimer);
  bannerTimer = setTimeout(() => { b.hidden = true; }, 12000);
}
function hideBanner() { $("banner").hidden = true; }

function logOp(text, isErr = false) {
  const log = $("opLog");
  const div = document.createElement("div");
  if (isErr) div.className = "err";
  div.textContent = text;
  log.prepend(div);
  while (log.children.length > 6) log.lastChild.remove();
}

async function doOp(opName, params, label) {
  logOp(`${label}…`);
  try {
    const result = await call("run_op", { opName, params });
    const compact = JSON.stringify(result);
    logOp(`${label}: done${compact ? " — " + compact.slice(0, 300) : ""}`);
    refreshStatus();
    return result;
  } catch (e) {
    logOp(`${label}: ${e}`, true);
    return null;
  }
}

function setPill(ready) {
  const pill = $("statusPill");
  pill.className = "pill " + (ready ? "ready" : "starting");
  pill.textContent = ready ? "Ready" : "Starting...";
}

function renderSlots(slots) {
  const tb = $("slotRows");
  if (!slots || !slots.length) {
    tb.innerHTML = `<tr><td colspan="13">No slots reported.</td></tr>`;
    return;
  }
  tb.innerHTML = slots.map((s) => {
    const state = String(s.state || "");
    const health = s.health
      ? (s.health.passed
          ? `<span class="pass" title="${esc(s.health.checks?.length ?? 0)} checks · ${esc(fmtTime(s.health.at))}">Pass</span>`
          : `<span class="fail" title="${esc(s.health.checks?.length ?? 0)} checks · ${esc(fmtTime(s.health.at))}">Fail</span>`)
      : "—";
    const job = s.job ? esc(s.job.name) : "—";
    return `<tr>
      <td><strong>${esc(s.name)}</strong><br><span class="muted">${esc(s.repo)}</span></td>
      <td>${esc(s.pool)}</td>
      <td><span class="badge mode-${esc(s.mode)}">${esc(s.mode)}</span></td>
      <td><span class="badge st-${esc(state.toLowerCase())}">${esc(state)}</span><br><span class="muted">${esc(s.detail || "")}</span></td>
      <td>${s.runner_id ?? "—"}</td>
      <td>${esc(s.cpus)}</td>
      <td>${esc(s.threads)}</td>
      <td>${fmtMB(s.memory_limit_mb)}</td>
      <td>${job}</td>
      <td>${health}</td>
      <td>${esc(s.jobs_done)}</td>
      <td>${((s.cpu_percent || 0) / 100).toFixed(2)} thr</td>
      <td>${fmtMB(s.memory_mb)}</td>
    </tr>`;
  }).join("");
}

function renderTelemetry(t) {
  if (!t) return;
  $("tThreads").textContent = `${t.threads_allocated} / ${t.thread_budget}`;
  $("tThreadsBar").style.width = t.thread_budget ? Math.min(100, (t.threads_allocated / t.thread_budget) * 100) + "%" : "0%";
  $("tThreadsBar").parentElement.setAttribute("aria-label", `Thread budget usage: ${t.threads_allocated} of ${t.thread_budget}`);
  $("tRunnerCpu").textContent = `${(t.runner_cpu_threads || 0).toFixed(2)} thr`;
  $("tRunnerMem").textContent = fmtMB(t.runner_mem_mb);
  $("tHostCpu").textContent = `${(t.host_cpu_percent || 0).toFixed(1)}%`;
  $("tHostCpuSub").textContent = `across ${t.host_threads} host threads`;
  $("tHostMem").textContent = `${fmtMB(t.host_mem_used_mb)} / ${fmtMB(t.host_mem_total_mb)}`;
  $("tWsl").textContent = `${t.wsl_vm_cpus || 0} vCPU · ${fmtMB(t.wsl_vm_mem_avail_mb)} free`;
  const sc = t.sccache || [];
  $("sccacheList").innerHTML = sc.length
    ? sc.map((s) =>
        `<div><strong>${esc(s.pool)}</strong> sccache — requests ${esc(s.requests)}, hits ${esc(s.hits)}, misses ${esc(s.misses)}, hit rate ${(s.hit_rate * 100).toFixed(2)}%, cache ${fmtMB(s.cache_size_mb)}</div>`
      ).join("")
    : "sccache: no stats yet.";
}

function renderPools(config) {
  const wrap = $("poolCards");
  const pools = config?.pools || [];
  if (!pools.length) {
    wrap.innerHTML = `<p class="muted">No pools in configuration.</p>`;
    return;
  }
  wrap.innerHTML = pools.map((p) => `
    <div class="card" data-pool="${esc(p.id)}">
      <h3>${esc(p.id)}</h3>
      <p><strong>${esc(p.repo)}</strong> · ${esc(p.platform)}${p.distro ? " · " + esc(p.distro) : ""}</p>
      <p class="muted">${esc(p.count)} × ${esc(p.threads_per_runner)} threads · ${fmtMB(p.memory_mb_per_runner)} per slot${p.sccache ? ` · sccache port ${esc(p.sccache_port)}+n` : " · sccache off"}</p>
      <p>Mode <span class="badge mode-${esc(p.mode)}">${esc(p.mode)}</span>${p.enabled ? "" : ' <span class="badge">disabled</span>'}</p>
      <p class="muted">Labels: ${esc((p.labels || []).join(", ") || "defaults")}</p>
      <div class="poolActions">
        <button type="button" data-act="start" aria-label="Start pool ${esc(p.id)}">Start</button>
        <button type="button" data-act="pause" aria-label="Pause pool ${esc(p.id)} (drain current jobs)">Pause</button>
        <button type="button" data-act="resume" aria-label="Resume pool ${esc(p.id)}">Resume</button>
        <button type="button" data-act="health" aria-label="Run a quick health check on pool ${esc(p.id)}">Health check</button>
      </div>
      <div class="modeForm">
        <label>Mode
          <select data-mode-select aria-label="New mode for pool ${esc(p.id)}">
            <option value="probe" ${p.mode === "probe" ? "selected" : ""}>probe</option>
            <option value="live" ${p.mode === "live" ? "selected" : ""}>live</option>
          </select>
        </label>
        <label><input type="checkbox" data-mode-confirm aria-label="Confirm mode change for pool ${esc(p.id)}"> Confirm</label>
        <button type="button" data-act="mode" disabled aria-label="Apply mode change to pool ${esc(p.id)}">Apply mode</button>
      </div>
    </div>`).join("");

  const stopSel = $("stopPool");
  stopSel.innerHTML = `<option value="">All pools</option>` +
    pools.map((p) => `<option value="${esc(p.id)}">${esc(p.id)}</option>`).join("");
}

function renderJobs(jobs) {
  const tb = $("jobRows");
  if (!jobs || !jobs.length) {
    tb.innerHTML = `<tr><td colspan="8">No jobs recorded yet.</td></tr>`;
    return;
  }
  tb.innerHTML = [...jobs].reverse().map((j) => `<tr>
    <td>${esc(fmtTime(j.started))}</td>
    <td>${esc(j.slot)}</td>
    <td>${esc(j.name)}</td>
    <td>${esc(j.result)}</td>
    <td>${esc(j.verdict || "—")}</td>
    <td>${fmtDur(j.duration_s)}</td>
    <td>${j.rerun ? "yes" : "no"}</td>
    <td>${j.run_id ?? "—"}</td>
  </tr>`).join("");
}

function renderEvents(events) {
  const tb = $("eventRows");
  if (!events || !events.length) {
    tb.innerHTML = `<tr><td colspan="5">No events.</td></tr>`;
    return;
  }
  tb.innerHTML = events.map((e) => `<tr>
    <td>${esc(fmtTime(e.at))}</td>
    <td>${esc(e.kind)}</td>
    <td>${esc(e.level)}</td>
    <td>${esc(e.slot || "—")}</td>
    <td>${esc(e.message)}</td>
  </tr>`).join("");
}

function renderInterfaces(list) {
  const ul = $("interfaceList");
  if (!list || !list.length) {
    ul.innerHTML = `<li class="muted">No interfaces reported.</li>`;
    return;
  }
  ul.innerHTML = list.map((i) => `<li>
    <span class="dot ${i.enabled ? "on" : ""}" aria-hidden="true"></span>
    <strong>${esc(i.title)}</strong>
    <span class="muted">${esc(i.transport)} · ${esc(i.endpoint)}${i.notes ? " · " + esc(i.notes) : ""}</span>
  </li>`).join("");
}

function renderRunners(groups) {
  const el = $("runnerList");
  const all = groups.flat();
  if (!all.length) {
    el.textContent = "No GitHub registrations reported.";
    return;
  }
  el.innerHTML = all.map((r) =>
    `<div><strong>${esc(r.name)}</strong> — ${esc(r.status)}${r.busy ? " · busy" : ""} · id ${esc(r.id)} · labels: ${esc((r.labels || []).join(", "))}</div>`
  ).join("");
}

let statusBusy = false;
async function refreshStatus() {
  if (statusBusy) return;
  statusBusy = true;
  try {
    const ping = await call("daemon_ping");
    if (!ping || !ping.ok) {
      setPill(false);
      $("metaLine").textContent = "Waiting for the supervisor to come up…";
      if (ping?.error) showBanner(ping.error);
      return;
    }
    setPill(true);
    hideBanner();
    if (ping.base) $("baseLine").textContent = ping.base;
    const st = await call("get_status");
    $("metaLine").textContent = `${st.host} · supervisor ${st.supervisor} · v${st.version}`;
    renderSlots(st.slots);
    renderTelemetry(st.telemetry);
    if (st.config_problems && st.config_problems.length) {
      showBanner("Configuration problems: " + st.config_problems.join("; "));
    }
  } catch (e) {
    setPill(false);
    $("metaLine").textContent = "Starting…";
    showBanner(String(e));
  } finally {
    statusBusy = false;
  }
}

let secondaryBusy = false;
async function refreshSecondary() {
  if (secondaryBusy) return;
  secondaryBusy = true;
  try {
    const cfg = await call("get_config");
    renderPools(cfg.config);
    $("configView").textContent = cfg.toml || JSON.stringify(cfg.config, null, 2);
    const repos = [...new Set((cfg.config?.pools || []).map((p) => p.repo))];
    const groups = await Promise.all(
      repos.map((r) => call("get_github_runners", { repo: r }).catch(() => []))
    );
    renderRunners(groups);
  } catch (e) {
    $("poolCards").innerHTML = `<p class="muted">Pools unavailable: ${esc(e)}</p>`;
  }
  try {
    renderJobs(await call("get_jobs", { limit: 30 }));
  } catch { /* jobs panel keeps last state */ }
  try {
    await refreshEvents();
  } catch { /* events panel keeps last state */ }
  try {
    renderInterfaces(await call("get_interfaces"));
  } catch { /* interfaces panel keeps last state */ }
  secondaryBusy = false;
}

async function refreshEvents() {
  const kind = $("eventKind").value || undefined;
  const events = await call("get_events", { kind, limit: 60 });
  renderEvents(events);
}

function wireEvents() {
  $("refreshBtn").addEventListener("click", () => { refreshStatus(); refreshSecondary(); });
  $("eventKind").addEventListener("change", () => refreshEvents().catch(() => {}));

  $("poolCards").addEventListener("click", (ev) => {
    const btn = ev.target.closest("button[data-act]");
    if (!btn) return;
    const card = btn.closest("[data-pool]");
    const pool = card.dataset.pool;
    const act = btn.dataset.act;
    if (act === "start") doOp("start", { pool }, `Start pool ${pool}`);
    else if (act === "pause") doOp("pause", { pool, drain: true }, `Pause pool ${pool}`);
    else if (act === "resume") doOp("resume", { pool }, `Resume pool ${pool}`);
    else if (act === "health") doOp("health_check", { pool, full: false }, `Health check ${pool}`);
    else if (act === "mode") {
      const mode = card.querySelector("[data-mode-select]").value;
      doOp("pool_set", { pool, mode }, `Set pool ${pool} mode=${mode}`);
    }
  });
  $("poolCards").addEventListener("change", (ev) => {
    if (ev.target.matches("[data-mode-confirm]")) {
      const card = ev.target.closest("[data-pool]");
      card.querySelector("[data-act='mode']").disabled = !ev.target.checked;
    }
  });

  $("recoveryScanBtn").addEventListener("click", () =>
    doOp("recovery_scan", {}, "Recovery scan"));

  $("rerunForm").addEventListener("submit", async (ev) => {
    ev.preventDefault();
    const repo = $("rerunRepo").value.trim();
    const runId = Number($("rerunId").value);
    if (!repo || !Number.isFinite(runId) || runId < 1) {
      logOp("Re-run infra failures: enter a repo and a valid run ID.", true);
      return;
    }
    const dry = $("rerunDry").checked;
    const result = await doOp("rerun_infra", { repo, run_id: runId, dry_run: dry },
      `Re-run infra failures (${repo} run ${runId}${dry ? ", dry run" : ""})`);
    const pre = $("rerunResult");
    pre.hidden = false;
    pre.textContent = result ? JSON.stringify(result, null, 2) : "No result (see operation log).";
  });

  $("powerConfirm").addEventListener("change", (ev) => {
    $("suspendBtn").disabled = !ev.target.checked;
    $("resumeBtn").disabled = !ev.target.checked;
  });
  $("suspendBtn").addEventListener("click", () => doOp("simulate_suspend", {}, "Simulate sleep"));
  $("resumeBtn").addEventListener("click", () =>
    doOp("simulate_resume", { reason: "GUI power simulation" }, "Simulate wake"));

  $("stopConfirm").addEventListener("change", (ev) => {
    $("stopBtn").disabled = !ev.target.checked;
  });
  $("stopBtn").addEventListener("click", () => {
    const pool = $("stopPool").value || undefined;
    doOp("stop", { pool, confirm: true }, `Stop now (${pool || "all pools"})`);
  });

  $("autostartBtn").addEventListener("click", () =>
    doOp("autostart", { install: true }, "Install autostart tasks"));
}

function init() {
  wireEvents();
  if (!tauriInvoke) {
    showBanner("Open the AutoRunners desktop app (autorunners-gui.exe) to control the service from here.");
  }
  refreshStatus();
  refreshSecondary();
  setInterval(refreshStatus, 2000);
  setInterval(refreshSecondary, 10000);
}

init();
