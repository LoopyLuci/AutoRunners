//! The supervisor: owns config, slots, recovery, power handling, telemetry, and the one operation dispatcher.
use crate::backend::{self, SlotCtx};
use crate::github::Gh;
use crate::store::{Events, Jobs, Killed, LedgerFile};
use anyhow::Result;
use ar_core::config::{plan, Config, SlotPlan};
use ar_core::model::*;
use chrono::Utc;
use futures_util::StreamExt;
use parking_lot::{Mutex, RwLock};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};

/// Lines of a child pipe, decoded lossily (never stops on invalid UTF-8), without trailing CR/LF.
pub fn lossy_lines<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    r: R,
) -> impl futures_util::Stream<Item = String> + Send {
    async_stream::stream! {
        let mut br = BufReader::new(r);
        let mut buf = Vec::with_capacity(512);
        loop {
            buf.clear();
            match br.read_until(b'\n', &mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => { while matches!(buf.last(), Some(b'\n') | Some(b'\r')) { buf.pop(); } yield String::from_utf8_lossy(&buf).into_owned(); }
            }
        }
    }
}
use tokio::sync::{watch, Notify};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Desired {
    Run,
    PauseDrain,
    PauseNow,
    Remove,
}

pub struct Slot {
    pub ctx: RwLock<SlotCtx>,
    pub status: RwLock<SlotStatus>,
    pub desired: watch::Sender<Desired>,
    pub health_now: Notify,
    pub health_full: AtomicBool,
    /// Set after `recovery.quarantine_after` consecutive infrastructure failures: the slot takes no jobs
    /// until a resume (or manual health check) clears it.
    pub infra_quarantine: AtomicBool,
    pub cpu_prev: Mutex<(i64, std::time::Instant)>,
    /// The CPUs the slot holds right now (its home when idle; more while busy under dynamic allocation).
    pub live: RwLock<Vec<u32>>,
    /// The running WSL listener was started with cpuset pinning, so its CPUs can change while it runs.
    pub pin_dynamic: AtomicBool,
    /// The last failed attempt to re-pin the slot (message, when): logged once, retried after 30 s.
    pub apply_fail: Mutex<Option<(String, std::time::Instant)>>,
    #[cfg(windows)]
    pub job: Mutex<Option<Arc<crate::win::Job>>>,
}

impl Slot {
    /// Follow the desired state from now on, starting with what it already is: the first `changed()` returns at
    /// once, so a pause sent while nothing was subscribed (registration, say) is still acted on.
    fn follow_desired(&self) -> watch::Receiver<Desired> {
        let mut rx = self.desired.subscribe();
        rx.mark_changed();
        rx
    }
}

pub struct Daemon {
    pub cfg: RwLock<Config>,
    pub cfg_path: PathBuf,
    pub data: PathBuf,
    pub gh: Gh,
    pub slots: RwLock<BTreeMap<String, Arc<Slot>>>,
    pub events: Events,
    pub jobs: Jobs,
    pub ledger: LedgerFile,
    pub telemetry: RwLock<Telemetry>,
    pub suspended: AtomicBool,
    /// Bumped on wake: every slot restarts from a clean, health-checked state.
    pub generation: watch::Sender<u64>,
    pub started: chrono::DateTime<Utc>,
    pub token: RwLock<String>,
    pub last_resume: Mutex<Option<std::time::Instant>>,
    pub scan_lock: tokio::sync::Mutex<()>,
    pub host_cpus: u32,
    pub tele_tx: tokio::sync::broadcast::Sender<Telemetry>,
    pub sccache: RwLock<BTreeMap<String, SccacheStats>>,
    pub fabric: crate::fabric::Fabric,
    /// Other hosts' daemons (`[[remote]]`): last polled state, shared with the poll loop.
    pub remotes: crate::remotes::Remotes,
    /// Wakes the allocation loop: a slot started or finished a job, or the allocation settings changed.
    pub rebalance_now: Notify,
    alloc_lock: tokio::sync::Mutex<()>,
}

pub type D = Arc<Daemon>;

fn host_cpus() -> u32 {
    #[cfg(windows)]
    {
        crate::win::logical_cpus()
    }
    #[cfg(not(windows))]
    {
        std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(1)
    }
}

/// Consecutive-infra-failure counter. A job the supervisor itself stopped says nothing about the slot, so it is
/// not counted. Returns the new count and whether the slot must now be quarantined (`quarantine_after` 0 = never).
pub fn infra_streak(prev: u32, killed_by_us: bool, quarantine_after: u32) -> (u32, bool) {
    if killed_by_us {
        return (prev, false);
    }
    let n = prev + 1;
    (n, quarantine_after > 0 && n >= quarantine_after)
}

impl Daemon {
    /// The forge a repo lives on. GitHub goes through the `gh` CLI; DevPlat through its REST API.
    pub fn forge_for(&self, cfg: &Config, repo: &str) -> Arc<dyn ar_core::forge::Forge> {
        match cfg.repo(repo) {
            Some(r) if r.forge == ar_core::config::ForgeKind::Devplat => {
                Arc::new(crate::devplat::DevplatForge::new(
                    r.url.as_deref().unwrap_or(""),
                    r.pool.as_deref().unwrap_or(""),
                    r.credential_file.as_deref().unwrap_or(""),
                ))
            }
            _ => Arc::new(crate::github::GithubForge(self.gh.clone())),
        }
    }

    /// Did AutoRunners itself stop this job (sleep, pause, shutdown)? Matches the supervisor-kill ledger on
    /// runner + job name within 30 minutes of the job's completion. Shared by the scan and the manual re-run.
    pub fn was_killed_by_us(
        &self,
        runner: &str,
        job: &str,
        done: Option<chrono::DateTime<Utc>>,
    ) -> bool {
        crate::store::killed_by_us(&self.ledger.l.lock().killed, runner, job, done)
    }

    pub fn new(cfg: Config, cfg_path: PathBuf, data: PathBuf, token: String) -> D {
        let gh = Gh::new(&cfg.host.gh);
        let (gtx, _) = watch::channel(0);
        let (ttx, _) = tokio::sync::broadcast::channel(64);
        // Last-known sccache stats from before a restart (persisted by the probe loop);
        // the live servers' counters restart with them, so this only bridges the gap.
        let sccache_seed: BTreeMap<String, SccacheStats> =
            std::fs::read_to_string(data.join("sccache-state.json"))
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
        Arc::new(Daemon {
            events: Events::open(data.join("events.jsonl")),
            jobs: Jobs::open(data.join("jobs.jsonl")),
            ledger: LedgerFile::open(data.join("ledger.json")),
            cfg: RwLock::new(cfg),
            cfg_path,
            data,
            gh,
            slots: RwLock::new(BTreeMap::new()),
            telemetry: RwLock::new(Telemetry::default()),
            suspended: AtomicBool::new(false),
            generation: gtx,
            started: Utc::now(),
            token: RwLock::new(token),
            last_resume: Mutex::new(None),
            scan_lock: tokio::sync::Mutex::new(()),
            host_cpus: host_cpus(),
            tele_tx: ttx,
            sccache: RwLock::new(sccache_seed),
            fabric: Default::default(),
            remotes: Default::default(),
            rebalance_now: Notify::new(),
            alloc_lock: tokio::sync::Mutex::new(()),
        })
    }

    pub fn ev(&self, kind: &str, level: &str, slot: Option<&str>, msg: impl Into<String>) {
        self.events.emit(kind, level, slot, msg, Value::Null);
    }
    pub fn evd(
        &self,
        kind: &str,
        level: &str,
        slot: Option<&str>,
        msg: impl Into<String>,
        data: Value,
    ) {
        self.events.emit(kind, level, slot, msg, data);
    }

    fn ctx_for(&self, cfg: &Config, p: &SlotPlan) -> SlotCtx {
        SlotCtx {
            pool: cfg.pool(&p.pool).unwrap().clone(),
            plan: p.clone(),
            host: cfg.host.name.clone(),
            runner_version: cfg.host.runner_version.clone(),
            min_free_gb: cfg.health.min_free_disk_gb,
            dynamic: cfg.allocation.is_dynamic(),
            env_cpus: None,
            devplat: crate::backend::DevplatCtx::for_pool(cfg, cfg.pool(&p.pool).unwrap()),
        }
    }

    /// Bring the set of slot tasks in line with the config: start new slots, restart changed ones, remove deleted ones.
    pub fn reconcile(self: &Arc<Self>, initial: Desired) {
        let cfg = self.cfg.read().clone();
        let want: BTreeMap<String, SlotCtx> = plan(&cfg)
            .iter()
            .map(|p| (p.name.clone(), self.ctx_for(&cfg, p)))
            .collect();
        let mut slots = self.slots.write();
        let names: Vec<String> = slots.keys().cloned().collect();
        for n in names {
            let s = slots.get(&n).unwrap().clone();
            match want.get(&n) {
                None => {
                    s.desired.send_replace(Desired::Remove);
                    slots.remove(&n);
                    self.ev(
                        "config",
                        "info",
                        Some(&n),
                        "slot removed from config; stopping it",
                    );
                }
                Some(c) => {
                    let old = s.ctx.read().clone();
                    // Priority and the thread maximum only steer the allocator: no restart for them.
                    let mut old_core = old.pool.clone();
                    old_core.priority = c.pool.priority;
                    old_core.max_threads_per_runner = c.pool.max_threads_per_runner;
                    let restart = old.plan != c.plan
                        || old_core != c.pool
                        || old.devplat != c.devplat
                        || old.runner_version != c.runner_version
                        || old.dynamic != c.dynamic;
                    if old.pool != c.pool || old.dynamic != c.dynamic || old.plan != c.plan {
                        *s.ctx.write() = c.clone();
                        {
                            let mut st = s.status.write();
                            st.threads_min = c.threads();
                            st.memory_limit_mb = c.plan.memory_mb;
                            st.mode = format!("{:?}", c.pool.mode).to_lowercase();
                        }
                    }
                    if restart {
                        self.set_live(&s, c.plan.cpus.clone());
                        self.ev("config", "info", Some(&n), format!("slot settings changed (cpus {}, {} MB, {:?}); it restarts after its current job", ar_core::config::cpu_list(&c.plan.cpus), c.plan.memory_mb, c.pool.mode));
                        // Re-register with the new settings once idle (drain keeps a running job alive).
                        if *s.desired.borrow() == Desired::Run {
                            s.desired.send_replace(Desired::PauseDrain);
                            let s2 = s.clone();
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(300)).await;
                                s2.desired.send_replace(Desired::Run);
                            });
                        }
                    }
                }
            }
        }
        let done_counts = self.jobs.count_by_slot();
        // A pool the user paused stays paused: at startup, and when a config change adds slots to it.
        let (all_paused, paused) = crate::exec::paused_pools(self);
        for (n, c) in want {
            if slots.contains_key(&n) {
                continue;
            }
            let start = if all_paused || paused.contains(&c.pool.id) {
                Desired::PauseNow
            } else {
                initial
            };
            let s = Self::new_slot(c, start, done_counts.get(&n).copied().unwrap_or(0));
            slots.insert(n.clone(), s.clone());
            let d = self.clone();
            tokio::spawn(async move {
                d.slot_main(s).await;
            });
        }
        drop(slots);
        self.rebalance_now.notify_one();
    }

    /// A slot in its first state (stopped), before its task starts.
    fn new_slot(c: SlotCtx, initial: Desired, jobs_done: u64) -> Arc<Slot> {
        let n = c.plan.name.clone();
        let (tx, _) = watch::channel(initial);
        let st = SlotStatus {
            name: n.clone(),
            pool: c.pool.id.clone(),
            repo: c.pool.repo.clone(),
            platform: format!("{:?}", c.pool.platform).to_lowercase(),
            mode: format!("{:?}", c.pool.mode).to_lowercase(),
            n: c.plan.n,
            state: SlotState::Stopped,
            detail: String::new(),
            cpus: ar_core::config::cpu_list(&c.plan.cpus),
            threads: c.threads(),
            threads_min: c.threads(),
            memory_limit_mb: c.plan.memory_mb,
            runner_id: None,
            job: None,
            health: None,
            jobs_done,
            infra_failures_in_row: 0,
            cpu_percent: 0.0,
            memory_mb: 0.0,
            since: Utc::now(),
            enforced: None,
        };
        Arc::new(Slot {
            live: RwLock::new(c.plan.cpus.clone()),
            pin_dynamic: AtomicBool::new(false),
            apply_fail: Mutex::new(None),
            ctx: RwLock::new(c),
            status: RwLock::new(st),
            desired: tx,
            health_now: Notify::new(),
            health_full: AtomicBool::new(true),
            infra_quarantine: AtomicBool::new(false),
            cpu_prev: Mutex::new((0, std::time::Instant::now())),
            #[cfg(windows)]
            job: Mutex::new(None),
        })
    }

    /// Record the CPUs a slot holds now (status shows them).
    fn set_live(&self, s: &Slot, cpus: Vec<u32>) {
        let mut st = s.status.write();
        st.cpus = ar_core::config::cpu_list(&cpus);
        st.threads = cpus.len() as u32;
        drop(st);
        *s.live.write() = cpus;
    }

    /// The CPU set every slot should hold now. Static mode: each slot's own CPUs. Dynamic: the allocator, from the
    /// slots that are running a job (plus `assume_busy`, to ask what a job starting on that slot would get).
    pub fn alloc_targets(&self, assume_busy: Option<&str>) -> BTreeMap<String, Vec<u32>> {
        let cfg = self.cfg.read();
        let mut reqs = vec![];
        let mut prev = BTreeMap::new();
        for (name, s) in self.slots.read().iter() {
            let ctx = s.ctx.read();
            reqs.push(ar_core::alloc::SlotReq {
                id: name.clone(),
                platform: ctx.pool.platform,
                busy: s.status.read().state == SlotState::Busy
                    || assume_busy == Some(name.as_str()),
                priority: ctx.pool.priority,
                max: ctx.pool.max_threads_per_runner,
                home: ctx.plan.cpus.clone(),
            });
            prev.insert(name.clone(), s.live.read().clone());
        }
        if !cfg.allocation.is_dynamic() {
            return reqs.into_iter().map(|r| (r.id, r.home)).collect();
        }
        ar_core::alloc::allocate(
            &reqs,
            &ar_core::alloc::cpu_pools(&cfg, self.host_cpus),
            cfg.budget.max_threads,
            &prev,
        )
    }

    /// The copy of a slot's context a listener is started with: pinned to the slot's home (nothing runs yet, the
    /// slot lends everything else), and with the job environment (`CARGO_BUILD_JOBS`, ...) sized for what a job
    /// starting on this slot would get right now. The listener's environment cannot change once it runs, so this
    /// is the figure for a job that starts in the next moments; the CPU set follows the load live.
    fn launch_ctx(&self, s: &Slot, ctx: &SlotCtx) -> SlotCtx {
        let mut c = ctx.clone();
        c.env_cpus = if ctx.dynamic {
            self.alloc_targets(Some(&ctx.plan.name))
                .remove(&ctx.plan.name)
        } else {
            None
        };
        s.pin_dynamic.store(ctx.dynamic, Ordering::SeqCst);
        self.set_live(s, ctx.plan.cpus.clone());
        c
    }

    /// Re-pin one running slot. Windows: the job object's affinity. WSL: the scope's cpuset.
    async fn apply_cpus(&self, s: &Slot, ctx: &SlotCtx, want: &[u32]) -> Result<()> {
        match ctx.pool.platform {
            ar_core::config::Platform::Windows => {
                #[cfg(windows)]
                {
                    let j = s
                        .job
                        .lock()
                        .clone()
                        .ok_or_else(|| anyhow::anyhow!("no job object yet"))?;
                    j.set_affinity(ar_core::config::affinity_mask(want))
                }
                #[cfg(not(windows))]
                {
                    let _ = (s, want);
                    anyhow::bail!("windows pools need Windows")
                }
            }
            ar_core::config::Platform::Wsl => backend::wsl_set_cpus(ctx, want).await,
        }
    }

    /// Recompute every slot's CPU set and apply the differences live. A failure is logged and the slot keeps
    /// its old set; a job is never stopped for it.
    pub async fn rebalance(self: &Arc<Self>) {
        let _g = self.alloc_lock.lock().await;
        let targets = self.alloc_targets(None);
        let mut work = vec![];
        for s in self.slots.read().values().cloned() {
            let ctx = s.ctx.read().clone();
            let Some(want) = targets.get(&ctx.plan.name).cloned() else {
                continue;
            };
            let cur = s.live.read().clone();
            let active = matches!(s.status.read().state, SlotState::Idle | SlotState::Busy);
            if !active {
                // No listener, nothing to re-pin: the next start pins to the home set.
                if cur != ctx.plan.cpus {
                    self.set_live(&s, ctx.plan.cpus.clone());
                }
                continue;
            }
            if want == cur {
                continue;
            }
            // A WSL listener started with a fixed taskset pin keeps it until it restarts.
            if ctx.pool.platform == ar_core::config::Platform::Wsl
                && !s.pin_dynamic.load(Ordering::SeqCst)
            {
                continue;
            }
            if let Some((_, t)) = s.apply_fail.lock().as_ref() {
                if t.elapsed() < Duration::from_secs(30) {
                    continue;
                }
            }
            work.push((s, ctx, want, cur));
        }
        // Slots that give CPUs up first, so two busy slots never share one for longer than needed.
        work.sort_by_key(|(_, _, w, c)| w.len() as i64 - c.len() as i64);
        for (s, ctx, want, cur) in work {
            let name = ctx.plan.name.clone();
            match self.apply_cpus(&s, &ctx, &want).await {
                Ok(()) => {
                    *s.apply_fail.lock() = None;
                    self.evd(
                        "alloc",
                        "info",
                        Some(&name),
                        format!(
                            "threads {} -> {} (min {}): cpus {}",
                            cur.len(),
                            want.len(),
                            ctx.plan.cpus.len(),
                            ar_core::config::cpu_list(&want)
                        ),
                        json!({"from": cur, "to": want}),
                    );
                    self.set_live(&s, want);
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    let mut f = s.apply_fail.lock();
                    let new = f.as_ref().map(|(m, _)| m != &msg).unwrap_or(true);
                    *f = Some((msg.clone(), std::time::Instant::now()));
                    drop(f);
                    if new {
                        self.ev(
                            "alloc",
                            "warn",
                            Some(&name),
                            format!(
                                "could not change CPUs to {} (keeping {}): {msg}",
                                ar_core::config::cpu_list(&want),
                                ar_core::config::cpu_list(&cur)
                            ),
                        );
                    }
                }
            }
        }
    }

    /// Rebalance at every job start/finish (via `rebalance_now`) and every `[allocation] tick_secs`.
    pub async fn alloc_loop(self: Arc<Self>) {
        loop {
            let secs = self.cfg.read().allocation.tick_secs.max(1);
            tokio::select! {
                _ = self.rebalance_now.notified() => { tokio::time::sleep(Duration::from_millis(150)).await; }
                _ = tokio::time::sleep(Duration::from_secs(secs)) => {}
            }
            if !self.suspended.load(Ordering::SeqCst) {
                self.rebalance().await;
            }
        }
    }

    fn set(&self, s: &Slot, st: SlotState, detail: impl Into<String>) {
        let detail = detail.into();
        let mut x = s.status.write();
        let was_busy = x.state == SlotState::Busy;
        if x.state != st || x.detail != detail {
            x.state = st;
            x.detail = detail;
            x.since = Utc::now();
        }
        let now_busy = x.state == SlotState::Busy;
        drop(x);
        if was_busy != now_busy {
            self.rebalance_now.notify_one();
        }
    }

    async fn wait_runnable(&self, s: &Slot) -> bool {
        let mut rx = s.desired.subscribe();
        loop {
            let d = *rx.borrow_and_update();
            if d == Desired::Remove {
                self.set(s, SlotState::Stopped, "removed");
                return false;
            }
            let susp = self.suspended.load(Ordering::SeqCst);
            if d == Desired::Run && !susp {
                return true;
            }
            self.set(
                s,
                if susp {
                    SlotState::Suspended
                } else {
                    SlotState::Paused
                },
                if susp {
                    "PC is asleep / waking"
                } else {
                    "paused"
                },
            );
            tokio::select! { _ = rx.changed() => {}, _ = tokio::time::sleep(Duration::from_secs(2)) => {} }
        }
    }

    pub async fn slot_main(self: Arc<Self>, s: Arc<Slot>) {
        let name = s.status.read().name.clone();
        let mut backoff = 5u64;
        let mut quarantines: Vec<std::time::Instant> = vec![];
        let mut last_full: Option<std::time::Instant> = None;
        loop {
            if !self.wait_runnable(&s).await {
                return;
            }
            if s.infra_quarantine.load(Ordering::SeqCst) {
                let n = s.status.read().infra_failures_in_row;
                self.ev(
                    "health",
                    "error",
                    Some(&name),
                    format!("{n} infrastructure failures in a row: slot quarantined until resumed"),
                );
                self.set(
                    &s,
                    SlotState::Quarantined,
                    format!("{n} infrastructure failures in a row; resume to re-check it"),
                );
                let mut rx = s.desired.subscribe();
                tokio::select! { _ = s.health_now.notified() => {}, _ = rx.changed() => {} }
                s.infra_quarantine.store(false, Ordering::SeqCst);
                s.status.write().infra_failures_in_row = 0;
                s.health_full.store(true, Ordering::SeqCst);
                continue;
            }
            let ctx = s.ctx.read().clone();
            let gen = *self.generation.borrow();
            // 1. clean
            self.set(&s, SlotState::Preparing, "cleaning work dir");
            if let Err(e) = backend::prepare(&ctx, &self.gh).await {
                self.ev(
                    "lifecycle",
                    "error",
                    Some(&name),
                    format!("prepare failed: {e:#}"),
                );
                self.backoff(&s, &mut backoff, format!("prepare failed: {e}"))
                    .await;
                continue;
            }
            // 2. health gate
            let every = self.cfg.read().health.full_check_every_mins;
            let full = s.health_full.swap(false, Ordering::SeqCst)
                || last_full
                    .map(|t| t.elapsed() > Duration::from_secs(every * 60))
                    .unwrap_or(true);
            self.set(
                &s,
                SlotState::HealthCheck,
                if full {
                    "full health check (probe build)"
                } else {
                    "quick health check"
                },
            );
            let rep = backend::health(&ctx, full).await;
            if full && rep.passed {
                last_full = Some(std::time::Instant::now());
            }
            let failed: Vec<String> = rep
                .checks
                .iter()
                .filter(|c| c.status == "fail")
                .map(|c| format!("{}: {}", c.name, c.detail))
                .collect();
            s.status.write().health = Some(rep.clone());
            if !rep.passed {
                s.health_full.store(true, Ordering::SeqCst);
                quarantines.retain(|t| t.elapsed() < Duration::from_secs(3600));
                quarantines.push(std::time::Instant::now());
                self.evd(
                    "health",
                    "error",
                    Some(&name),
                    format!(
                        "health check FAILED, slot quarantined (takes no jobs): {}",
                        failed.join("; ")
                    ),
                    serde_json::to_value(&rep).unwrap(),
                );
                self.set(&s, SlotState::Quarantined, failed.join("; "));
                // Retry the check with backoff; after 3 quarantines in an hour, wait for a manual resume.
                let wait = if quarantines.len() >= 3 {
                    24 * 3600
                } else {
                    300
                };
                let mut rx = s.desired.subscribe();
                tokio::select! { _ = tokio::time::sleep(Duration::from_secs(wait)) => {}, _ = s.health_now.notified() => {}, _ = rx.changed() => {} }
                continue;
            }
            self.evd(
                "health",
                "info",
                Some(&name),
                format!(
                    "health check passed ({}, {} checks, {} ms)",
                    if full { "full" } else { "quick" },
                    rep.checks.len(),
                    rep.duration_ms
                ),
                serde_json::to_value(&rep).unwrap(),
            );
            if *s.desired.borrow() != Desired::Run || self.suspended.load(Ordering::SeqCst) {
                continue;
            }
            // DevPlat slots do not register anywhere: the runner claims one job with the pool credential.
            if ctx.devplat.is_some() {
                let ok = self.run_devplat(&s, &ctx, gen).await;
                s.status.write().job = None;
                if ok {
                    backoff = 5;
                } else {
                    self.backoff(
                        &s,
                        &mut backoff,
                        "devplat runner exited abnormally; restarting".into(),
                    )
                    .await;
                }
                continue;
            }
            // 3. register (ephemeral: one job, then the registration is gone)
            self.set(&s, SlotState::Registering, "registering with GitHub");
            // Clear this slot's earlier registrations first; one GitHub cannot delete (still "busy") is skipped
            // by registering under a fresh name, so the new listener never inherits its stuck session.
            let reg_name = self.reserve_runner_name(&ctx).await;
            let (labels, nodef) = ctx.pool.labels_for_name(&ctx.host, &reg_name);
            let rid = match self.gh.registration_token(&ctx.pool.repo).await {
                Err(e) => {
                    self.backoff(&s, &mut backoff, format!("no registration token: {e}"))
                        .await;
                    continue;
                }
                Ok(tok) => match backend::configure(&ctx, &reg_name, &tok, &labels, nodef).await {
                    Err(e) => {
                        self.ev(
                            "lifecycle",
                            "error",
                            Some(&name),
                            format!("register failed: {e:#}"),
                        );
                        self.backoff(&s, &mut backoff, format!("register failed: {e}"))
                            .await;
                        continue;
                    }
                    Ok(id) => id,
                },
            };
            s.status.write().runner_id = Some(rid);
            self.ev(
                "lifecycle",
                "info",
                Some(&name),
                format!(
                    "registered as runner {rid} on {} with labels [{}]{}",
                    ctx.pool.repo,
                    labels.join(", "),
                    if nodef {
                        " (probe: no default labels, real jobs cannot match)"
                    } else {
                        ""
                    }
                ),
            );
            // 4. run one job
            let ok = self.run_once(&s, &ctx, gen).await;
            s.status.write().job = None;
            if ok {
                backoff = 5;
            } else {
                self.backoff(
                    &s,
                    &mut backoff,
                    "runner exited abnormally; restarting".into(),
                )
                .await;
            }
        }
    }

    async fn backoff(&self, s: &Slot, b: &mut u64, why: String) {
        let name = s.status.read().name.clone();
        self.set(s, SlotState::Backoff, format!("{why} (retry in {}s)", b));
        self.ev(
            "lifecycle",
            "warn",
            Some(&name),
            format!("{why}; retrying in {}s", b),
        );
        let mut rx = s.desired.subscribe();
        tokio::select! { _ = tokio::time::sleep(Duration::from_secs(*b)) => {}, _ = rx.changed() => {} }
        *b = (*b * 2).min(300);
    }

    /// DevPlat slot life: run `devplat runner --claim --once` until it claims and finishes one job (an ephemeral
    /// slot, like a GitHub one). A run that finds nothing waiting ends at once; the slot waits a few seconds and
    /// asks again without re-cleaning or re-checking. Returns false on an abnormal exit (server unreachable,
    /// credential refused, crash), which makes the slot back off.
    async fn run_devplat(&self, s: &Arc<Slot>, ctx: &SlotCtx, gen: u64) -> bool {
        let name = ctx.plan.name.clone();
        let idle_poll = Duration::from_secs(5);
        let logp = self
            .data
            .join("logs")
            .join("slots")
            .join(format!("{name}.log"));
        let _ = std::fs::create_dir_all(logp.parent().unwrap());
        let mut drx = s.desired.subscribe();
        let mut grx = self.generation.subscribe();
        let re_claim = regex::Regex::new(r"claimed job (\d+) \((.*)\) of (.*)$").unwrap();
        loop {
            if *s.desired.borrow() != Desired::Run
                || self.suspended.load(Ordering::SeqCst)
                || *grx.borrow() != gen
            {
                return true;
            }
            let mut r = match backend::spawn(&self.launch_ctx(s, ctx)).await {
                Ok(r) => r,
                Err(e) => {
                    self.ev(
                        "lifecycle",
                        "error",
                        Some(&name),
                        format!("start failed: {e:#}"),
                    );
                    return false;
                }
            };
            #[cfg(windows)]
            {
                *s.job.lock() = r.job.clone();
            }
            self.set(s, SlotState::Idle, "waiting for a DevPlat job");
            let mut logf = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&logp)
                .ok();
            let mut out = Box::pin(lossy_lines(r.child.stdout.take().unwrap()));
            let mut err = Box::pin(lossy_lines(r.child.stderr.take().unwrap()));
            let mut current: Option<JobRecord> = None;
            let mut killed_why: Option<String> = None;
            let (mut out_done, mut err_done) = (false, false);
            let status = loop {
                tokio::select! {
                    l = out.next(), if !out_done => match l {
                        Some(line) => { if let Some(f) = logf.as_mut() { use std::io::Write; let _ = writeln!(f, "{} {}", Utc::now().format("%Y-%m-%dT%H:%M:%SZ"), line); } }
                        None => out_done = true,
                    },
                    l = err.next(), if !err_done => match l {
                        Some(line) => {
                            if let Some(f) = logf.as_mut() { use std::io::Write; let _ = writeln!(f, "{} [stderr] {}", Utc::now().format("%Y-%m-%dT%H:%M:%SZ"), line); }
                            if let Some(c) = re_claim.captures(&line) {
                                let jn = c[2].trim().to_string();
                                let j = JobRecord { slot: name.clone(), repo: ctx.pool.repo.clone(), name: jn.clone(), started: Utc::now(), finished: None, result: "Running".into(), duration_s: None, run_id: None, job_id: None, verdict: None, rerun: false };
                                self.jobs.upsert(j.clone());
                                current = Some(j);
                                s.status.write().job = Some(CurrentJob { name: jn.clone(), started: Some(Utc::now()) });
                                self.set(s, SlotState::Busy, format!("running: {jn}"));
                                self.ev("job", "info", Some(&name), format!("started DevPlat job '{jn}' (#{})", &c[1]));
                            }
                        }
                        None => err_done = true,
                    },
                    _ = std::future::ready(()), if out_done && err_done => break r.child.wait().await.ok(),
                    _ = drx.changed() => {
                        let d = *drx.borrow();
                        if d == Desired::Run { continue; }
                        if d == Desired::PauseDrain && current.is_some() { self.set(s, SlotState::Busy, "pausing after this job"); continue; }
                        killed_why = Some(match d { Desired::Remove => "slot removed", Desired::PauseNow => "stopped by user", _ => "paused" }.to_string());
                        break None;
                    },
                    _ = grx.changed() => { if *grx.borrow() != gen { killed_why = Some("PC slept; restarting slot after wake".into()); break None; } },
                }
            };
            backend::kill(ctx, &mut r).await;
            #[cfg(windows)]
            {
                *s.job.lock() = None;
            }
            if let Some(why) = killed_why {
                if let Some(mut j) = current.take() {
                    self.ledger.l.lock().killed.push(Killed {
                        runner: name.clone(),
                        job: j.name.clone(),
                        at: Utc::now(),
                        why: why.clone(),
                    });
                    self.ledger.save();
                    j.result = "Killed".into();
                    j.finished = Some(Utc::now());
                    j.duration_s =
                        Some((Utc::now() - j.started).num_milliseconds() as f64 / 1000.0);
                    j.verdict = Some(format!("infra: {why}"));
                    self.jobs.upsert(j.clone());
                    self.ev("recovery", "warn", Some(&name), format!("DevPlat job '{}' was stopped ({why}); DevPlat requeues it when its runner goes silent", j.name));
                }
                return true;
            }
            let code = status.and_then(|s| s.code()).unwrap_or(-1);
            if let Some(mut j) = current.take() {
                let res = if code == 0 { "Succeeded" } else { "Failed" };
                j.finished = Some(Utc::now());
                j.duration_s = Some((Utc::now() - j.started).num_milliseconds() as f64 / 1000.0);
                j.result = res.into();
                let jn = j.name.clone();
                self.jobs.upsert(j);
                s.status.write().jobs_done += 1;
                if code == 0 {
                    s.status.write().infra_failures_in_row = 0;
                }
                self.ev(
                    "job",
                    if code == 0 { "info" } else { "warn" },
                    Some(&name),
                    format!("job '{jn}' finished: {res}"),
                );
                return true;
            }
            if code != 0 {
                self.ev(
                    "lifecycle",
                    "warn",
                    Some(&name),
                    format!("devplat runner exited without a job (exit {code}); see the slot log"),
                );
                return false;
            }
            // Nothing waiting: ask again shortly.
            tokio::select! { _ = tokio::time::sleep(idle_poll) => {}, _ = drx.changed() => {}, _ = grx.changed() => {} }
        }
    }

    /// Delete this slot's leftover registrations on GitHub and return the name to register under: the slot's
    /// own name unless an old registration with it could not be deleted (see `pick_runner_name`).
    async fn reserve_runner_name(&self, ctx: &SlotCtx) -> String {
        let slot = ctx.plan.name.clone();
        let mut stuck = std::collections::BTreeSet::new();
        match self.gh.runners(&ctx.pool.repo).await {
            Ok(list) => {
                for r in list {
                    let n = r["name"].as_str().unwrap_or("");
                    if ar_core::config::slot_of_runner(n) != slot {
                        continue;
                    }
                    let id = r["id"].as_u64().unwrap_or(0);
                    if let Err(e) = self.gh.delete_runner(&ctx.pool.repo, id).await {
                        self.ev("lifecycle", "warn", Some(&slot), format!("old registration {n} (id {id}) cannot be removed yet ({e}); registering under a fresh name"));
                        stuck.insert(n.to_string());
                    }
                }
            }
            Err(e) => self.ev(
                "lifecycle",
                "warn",
                Some(&slot),
                format!("could not list runners to clear old registrations: {e}"),
            ),
        }
        ar_core::config::pick_runner_name(&slot, &stuck)
    }

    /// Runs the listener until its one job finishes (or we stop it). Returns false on an abnormal exit.
    async fn run_once(&self, s: &Arc<Slot>, ctx: &SlotCtx, gen: u64) -> bool {
        let name = ctx.plan.name.clone();
        let mut r = match backend::spawn(&self.launch_ctx(s, ctx)).await {
            Ok(r) => r,
            Err(e) => {
                self.ev(
                    "lifecycle",
                    "error",
                    Some(&name),
                    format!("start failed: {e:#}"),
                );
                return false;
            }
        };
        #[cfg(windows)]
        {
            *s.job.lock() = r.job.clone();
        }
        self.set(s, SlotState::Idle, "listening for a job");
        let logp = self
            .data
            .join("logs")
            .join("slots")
            .join(format!("{name}.log"));
        let _ = std::fs::create_dir_all(logp.parent().unwrap());
        let mut logf = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&logp)
            .ok();
        // Lossy line readers: the Windows listener writes OEM-codepage bytes (e.g. the check mark in
        // "Connected to GitHub"), which a strict UTF-8 reader rejects - and stopping reading would also
        // fill the pipe and stall the runner.
        let mut out = Box::pin(lossy_lines(r.child.stdout.take().unwrap()));
        let mut err = Box::pin(lossy_lines(r.child.stderr.take().unwrap()));
        let mut drx = s.follow_desired();
        let mut grx = self.generation.subscribe();
        let re_run = regex::Regex::new(r"Running job: (.+)$").unwrap();
        let re_done = regex::Regex::new(r"Job (.+) completed with result: (\w+)").unwrap();
        let mut current: Option<JobRecord> = None;
        let mut killed_why: Option<String> = None;
        let mut saw_job_end = false;
        let mut err_done = false;
        let mut conflict_since: Option<std::time::Instant> = None;
        let mut session_conflict = false;
        let status = loop {
            tokio::select! {
                l = out.next() => match l {
                    Some(line) => {
                        if let Some(f) = logf.as_mut() { use std::io::Write; let _ = writeln!(f, "{} {}", Utc::now().format("%Y-%m-%dT%H:%M:%SZ"), line); }
                        if let Some(c) = re_run.captures(&line) {
                            let jn = c[1].trim().to_string();
                            let j = JobRecord { slot: name.clone(), repo: ctx.pool.repo.clone(), name: jn.clone(), started: Utc::now(), finished: None, result: "Running".into(), duration_s: None, run_id: None, job_id: None, verdict: None, rerun: false };
                            self.jobs.upsert(j.clone()); current = Some(j);
                            s.status.write().job = Some(CurrentJob { name: jn.clone(), started: Some(Utc::now()) });
                            self.set(s, SlotState::Busy, format!("running: {jn}"));
                            self.ev("job", "info", Some(&name), format!("started job '{jn}'"));
                        } else if let Some(c) = re_done.captures(&line) {
                            let res = c[2].to_string(); saw_job_end = true;
                            if let Some(mut j) = current.take() { j.finished = Some(Utc::now()); j.duration_s = Some((Utc::now() - j.started).num_milliseconds() as f64 / 1000.0); j.result = res.clone(); self.jobs.upsert(j); }
                            s.status.write().jobs_done += 1;
                            if res == "Succeeded" { s.status.write().infra_failures_in_row = 0; }
                            let sc = self.sccache.read().get(&ctx.pool.id).cloned();
                            self.evd(
                                "job",
                                if res == "Succeeded" { "info" } else { "warn" },
                                Some(&name),
                                format!("job '{}' finished: {res}", c[1].trim()),
                                json!({"sccache": crate::telemetry::sccache_snapshot_value(sc.as_ref())}),
                            );
                        }
                    }
                    _ => break r.child.wait().await.ok(),
                },
                l = err.next(), if !err_done => { if l.is_none() { err_done = true; }
                    if let Some(line) = &l {
                        // After an unclean exit (crash, killed service, sleep) GitHub keeps the old listener session for a
                        // while and the new listener loops on "A session for this runner already exists". Drop the
                        // registration and register again (new id, new session) instead of waiting it out.
                        if line.contains("A session for this runner already exists") && current.is_none() {
                            let first = *conflict_since.get_or_insert_with(std::time::Instant::now);
                            if first.elapsed() > Duration::from_secs(120) { session_conflict = true; break None; }
                        }
                    }
                    if let Some(line) = l { if let Some(f) = logf.as_mut() { use std::io::Write; let _ = writeln!(f, "{} [stderr] {}", Utc::now().format("%Y-%m-%dT%H:%M:%SZ"), line); } } },
                _ = drx.changed() => {
                    let d = *drx.borrow();
                    let busy = current.is_some();
                    if d == Desired::Run { continue; }
                    if d == Desired::PauseDrain && busy { self.set(s, SlotState::Busy, "pausing after this job"); continue; }
                    killed_why = Some(match d { Desired::Remove => "slot removed", Desired::PauseNow => "stopped by user", _ => "paused" }.to_string());
                    break None;
                },
                _ = grx.changed() => { if *grx.borrow() != gen { killed_why = Some("PC slept; restarting slot after wake".into()); break None; } },
            }
        };
        if session_conflict {
            backend::kill(ctx, &mut r).await;
            #[cfg(windows)]
            {
                *s.job.lock() = None;
            }
            let rid = s.status.write().runner_id.take();
            let deleted = match rid {
                Some(id) => match self.gh.delete_runner(&ctx.pool.repo, id).await {
                    Ok(()) => "unregistered it".to_string(),
                    Err(e) => format!(
                        "could not unregister it ({e}); the next registration uses a fresh name"
                    ),
                },
                None => "no id to unregister".to_string(),
            };
            self.ev(
                "lifecycle",
                "warn",
                Some(&name),
                format!(
                    "GitHub still held the previous session for runner {}; {deleted}",
                    rid.map(|i| i.to_string()).unwrap_or("?".into())
                ),
            );
            return true;
        }
        let killed = killed_why.is_some();
        if let Some(why) = &killed_why {
            if let Some(mut j) = current.take() {
                self.ledger.l.lock().killed.push(Killed {
                    runner: name.clone(),
                    job: j.name.clone(),
                    at: Utc::now(),
                    why: why.clone(),
                });
                self.ledger.save();
                j.result = "Killed".into();
                j.finished = Some(Utc::now());
                j.duration_s = Some((Utc::now() - j.started).num_milliseconds() as f64 / 1000.0);
                j.verdict = Some(format!("infra: {why}"));
                self.jobs.upsert(j.clone());
                self.ev("recovery", "warn", Some(&name), format!("job '{}' was stopped ({why}); it will be re-run automatically once its run finishes", j.name));
            }
        }
        backend::kill(ctx, &mut r).await;
        #[cfg(windows)]
        {
            *s.job.lock() = None;
        }
        // An ephemeral registration that never got a job stays on GitHub as offline: delete it.
        if !saw_job_end {
            if let Some(id) = s.status.read().runner_id {
                let gh = self.gh.clone();
                let repo = ctx.pool.repo.clone();
                tokio::spawn(async move {
                    let _ = gh.delete_runner(&repo, id).await;
                });
            }
        }
        s.status.write().runner_id = None;
        if let Some(mut j) = current.take() {
            j.result = "Lost".into();
            j.finished = Some(Utc::now());
            self.jobs.upsert(j);
        }
        if killed {
            return true;
        }
        let code = status.and_then(|s| s.code()).unwrap_or(-1);
        if saw_job_end {
            true
        } else {
            self.ev(
                "lifecycle",
                "warn",
                Some(&name),
                format!("listener exited without finishing a job (exit {code})"),
            );
            code == 0
        }
    }

    pub fn set_desired(&self, pool: Option<&str>, d: Desired) -> usize {
        let mut n = 0;
        for s in self.slots.read().values() {
            if pool.map(|p| s.status.read().pool == p).unwrap_or(true) {
                // Not `send`: it drops the value when nothing is subscribed, which loses the pause.
                s.desired.send_replace(d);
                if d == Desired::Run {
                    s.health_now.notify_one();
                }
                n += 1;
            }
        }
        n
    }

    // ------------------------------------------------------------ power
    pub async fn on_suspend(self: &Arc<Self>, source: &str) {
        if self.suspended.swap(true, Ordering::SeqCst) {
            return;
        }
        let busy: Vec<String> = self
            .slots
            .read()
            .values()
            .filter(|s| s.status.read().job.is_some())
            .map(|s| s.status.read().name.clone())
            .collect();
        self.evd(
            "power",
            "warn",
            None,
            format!(
                "going to sleep ({source}): pausing every slot{}",
                if busy.is_empty() {
                    String::new()
                } else {
                    format!("; jobs on {} will be re-run after wake", busy.join(", "))
                }
            ),
            json!({"source": source, "busy": busy}),
        );
        // Bumping the generation stops every running listener (and records running jobs as killed-by-supervisor).
        self.generation.send_modify(|g| *g += 1);
        tokio::time::sleep(Duration::from_millis(1500)).await;
    }
    pub async fn on_resume(self: &Arc<Self>, source: &str) {
        {
            let mut l = self.last_resume.lock();
            if let Some(t) = *l {
                if t.elapsed() < Duration::from_secs(45) {
                    self.ev(
                        "power",
                        "info",
                        None,
                        format!("wake signal from {source} ignored (already handled)"),
                    );
                    return;
                }
            }
            *l = Some(std::time::Instant::now());
        }
        self.suspended.store(true, Ordering::SeqCst);
        self.evd("power", "info", None, format!("woke up ({source}): waiting for network, then every slot is health-checked and restarted"), json!({"source": source}));
        self.generation.send_modify(|g| *g += 1);
        for s in self.slots.read().values() {
            s.health_full.store(true, Ordering::SeqCst);
        }
        let mut ok = false;
        for _ in 0..24 {
            if self.gh.ok().await {
                ok = true;
                break;
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        self.suspended.store(false, Ordering::SeqCst);
        for s in self.slots.read().values() {
            s.health_now.notify_one();
        }
        self.ev(
            "power",
            if ok { "info" } else { "warn" },
            None,
            if ok {
                "network is back; slots resuming".to_string()
            } else {
                "GitHub still unreachable after 2 min; slots will keep retrying".to_string()
            },
        );
        // Jobs killed by the sleep get re-run as soon as their runs finish.
        let d = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(30)).await;
            let _ = d.scan().await;
        });
    }

    // ------------------------------------------------------------ recovery
    pub async fn scan(self: &Arc<Self>) -> Result<Value> {
        let _g = self.scan_lock.lock().await;
        let cfg = self.cfg.read().clone();
        let prefix = format!("ar-{}-", cfg.host.name.to_lowercase());
        let since = Utc::now() - chrono::Duration::hours(cfg.recovery.lookback_hours);
        let mut report = vec![];
        let repos: Vec<String> = cfg
            .repos
            .iter()
            .filter(|r| r.enabled && cfg.pools.iter().any(|p| p.repo == r.slug))
            .map(|r| r.slug.clone())
            .collect();
        {
            let mut l = self.ledger.l.lock();
            l.killed.retain(|k| k.at > since);
        }
        for repo in repos {
            let forge = self.forge_for(&cfg, &repo);
            let runs = match forge.list_runs(&repo, 40).await {
                Ok(r) => r,
                Err(e) => {
                    self.ev(
                        "recovery",
                        "warn",
                        None,
                        format!("{repo}: cannot list runs: {e}"),
                    );
                    continue;
                }
            };
            for run in runs {
                let id = run["id"].as_u64().unwrap_or(0);
                let attempt = run["run_attempt"].as_u64().unwrap_or(1);
                let concl = run["conclusion"].as_str().unwrap_or("");
                let updated = run["updated_at"]
                    .as_str()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|t| t.with_timezone(&Utc));
                if run["status"].as_str() != Some("completed")
                    || updated.map(|u| u < since).unwrap_or(true)
                {
                    continue;
                }
                if self.ledger.l.lock().evaluated.contains(&(id, attempt)) {
                    continue;
                }
                if !matches!(
                    concl,
                    "failure" | "cancelled" | "timed_out" | "startup_failure"
                ) {
                    self.ledger.l.lock().evaluated.push((id, attempt));
                    continue;
                }
                let jobs = match forge.list_jobs(&repo, id).await {
                    Ok(j) => j,
                    Err(_) => continue,
                };
                let failed: Vec<&Value> = jobs
                    .iter()
                    .filter(|j| {
                        matches!(
                            j["conclusion"].as_str(),
                            Some("failure" | "cancelled" | "timed_out")
                        )
                    })
                    .collect();
                let ours: Vec<&Value> = failed
                    .iter()
                    .copied()
                    .filter(|j| {
                        j["runner_name"]
                            .as_str()
                            .map(|n| n.starts_with(&prefix))
                            .unwrap_or(false)
                    })
                    .collect();
                if ours.is_empty() {
                    self.ledger.l.lock().evaluated.push((id, attempt));
                    continue;
                }
                let mut infra = vec![];
                let mut real = vec![];
                for j in &ours {
                    let jid = j["id"].as_u64().unwrap_or(0);
                    let rn = j["runner_name"].as_str().unwrap_or("").to_string();
                    let jn = j["name"].as_str().unwrap_or("").to_string();
                    let done = j["completed_at"]
                        .as_str()
                        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                        .map(|t| t.with_timezone(&Utc));
                    let killed = self.was_killed_by_us(&rn, &jn, done);
                    let facts = forge.job_facts(&repo, j, killed).await;
                    let v = ar_core::classify::classify(&facts);
                    // record the verdict in job history + slot counters
                    let vtxt = match &v {
                        ar_core::classify::Verdict::Infra(w) => format!("infra: {w}"),
                        ar_core::classify::Verdict::Real(w) => format!("real: {w}"),
                        ar_core::classify::Verdict::Cancelled => "cancelled by user".into(),
                        ar_core::classify::Verdict::Success => "success".into(),
                    };
                    {
                        let mut l = self.jobs.list.lock();
                        if let Some(r) = l.iter_mut().rev().find(|r| {
                            r.slot == ar_core::config::slot_of_runner(&rn)
                                && r.name == jn
                                && (r.verdict.is_none() || r.run_id.is_none())
                        }) {
                            r.verdict = Some(vtxt.clone());
                            r.run_id = Some(id);
                            r.job_id = Some(jid);
                        }
                    }
                    let first_time = {
                        let mut l = self.ledger.l.lock();
                        if l.judged_jobs.contains(&jid) {
                            false
                        } else {
                            l.judged_jobs.push(jid);
                            true
                        }
                    };
                    if first_time && v.is_infra() {
                        let q = cfg.recovery.quarantine_after;
                        if let Some(s) = self.slots.read().get(ar_core::config::slot_of_runner(&rn))
                        {
                            let (n, quarantine) = {
                                let mut st = s.status.write();
                                let r = infra_streak(st.infra_failures_in_row, killed, q);
                                st.infra_failures_in_row = r.0;
                                r
                            };
                            if quarantine {
                                s.health_full.store(true, Ordering::SeqCst);
                                s.infra_quarantine.store(true, Ordering::SeqCst);
                                self.ev("health", "error", Some(&rn), format!("{n} infrastructure failures in a row: quarantining the slot (resume to re-enable)"));
                            }
                        }
                    }
                    report.push(json!({"repo": repo, "run_id": id, "attempt": attempt, "job": jn, "job_id": jid, "runner": rn, "verdict": vtxt}));
                    if v.is_infra() {
                        infra.push((jid, jn));
                    } else if matches!(v, ar_core::classify::Verdict::Real(_)) {
                        real.push(jn);
                    }
                }
                let all_failed_are_our_infra = failed.len() == infra.len();
                self.ledger.l.lock().evaluated.push((id, attempt));
                if infra.is_empty() {
                    self.ledger.save();
                    continue;
                }
                if !cfg.recovery.auto_rerun {
                    self.ev(
                        "recovery",
                        "info",
                        None,
                        format!(
                            "{repo} run {id}: {} infra failure(s) found; auto re-run is off",
                            infra.len()
                        ),
                    );
                    self.ledger.save();
                    continue;
                }
                if !forge.can_rerun() {
                    self.evd("recovery", "info", None, format!("{repo} run {id}: {} infra failure(s); this forge requeues them itself, nothing to re-run from here", infra.len()), json!({"run_id": id}));
                    self.ledger.save();
                    continue;
                }
                if attempt >= cfg.recovery.max_run_attempts as u64 {
                    self.evd("recovery", "warn", None, format!("{repo} run {id}: infra failure(s) but run is on attempt {attempt} (cap {}); not re-running", cfg.recovery.max_run_attempts), json!({"run_id": id}));
                    self.ledger.save();
                    continue;
                }
                let (how, res) = if all_failed_are_our_infra {
                    (
                        "rerun-failed-jobs (gh run rerun --failed)",
                        forge.rerun_failed(&repo, id).await,
                    )
                } else {
                    // Mixed: re-run every infra-failed job one by one; real failures are never re-run.
                    let mut res = Ok(());
                    for (jid, _) in &infra {
                        if let Err(e) = forge.rerun_job(&repo, *jid).await {
                            res = Err(e);
                            break;
                        }
                    }
                    (
                        "per-job re-run (real failures in this run are left alone)",
                        res,
                    )
                };
                match res {
                    Ok(_) => {
                        let names: Vec<String> = infra.iter().map(|x| x.1.clone()).collect();
                        self.ledger.l.lock().reruns.push(crate::store::Rerun {
                            repo: repo.clone(),
                            run_id: id,
                            attempt,
                            at: Utc::now(),
                            jobs: names.clone(),
                            reason: "infrastructure failure".into(),
                            how: how.into(),
                        });
                        for r in self
                            .jobs
                            .list
                            .lock()
                            .iter_mut()
                            .filter(|r| r.run_id == Some(id) && names.contains(&r.name))
                        {
                            r.rerun = true;
                        }
                        self.evd(
                            "recovery",
                            "info",
                            None,
                            format!(
                                "{repo} run {id}: re-running {} ({how}); attempt {} of max {}",
                                names.join(", "),
                                attempt + 1,
                                cfg.recovery.max_run_attempts
                            ),
                            json!({"run_id": id, "jobs": names, "real_failures": real}),
                        );
                    }
                    Err(e) => self.ev(
                        "recovery",
                        "error",
                        None,
                        format!("{repo} run {id}: re-run failed: {e}"),
                    ),
                }
                self.ledger.save();
            }
        }
        {
            let mut l = self.ledger.l.lock();
            let n = l.evaluated.len();
            if n > 4000 {
                l.evaluated.drain(..n - 4000);
            }
            let n = l.judged_jobs.len();
            if n > 4000 {
                l.judged_jobs.drain(..n - 4000);
            }
        }
        self.ledger.save();
        Ok(json!({"judged": report}))
    }

    pub fn status(&self) -> Status {
        let cfg = self.cfg.read();
        let sup = if self.suspended.load(Ordering::SeqCst) {
            "suspended"
        } else if self
            .slots
            .read()
            .values()
            .all(|s| *s.desired.borrow() != Desired::Run)
        {
            "paused"
        } else {
            "running"
        };
        Status {
            version: ar_core::VERSION.into(),
            host: cfg.host.name.clone(),
            started: self.started,
            supervisor: sup.into(),
            slots: self
                .slots
                .read()
                .values()
                .map(|s| s.status.read().clone())
                .collect(),
            telemetry: self.telemetry.read().clone(),
            config_problems: cfg.validate(self.host_cpus),
            pending_reruns: self
                .ledger
                .l
                .lock()
                .reruns
                .iter()
                .rev()
                .take(20)
                .map(|r| serde_json::to_value(r).unwrap())
                .collect(),
            last_power_event: self.events.last_of("power"),
            fabric: self.fabric.snapshot(&cfg.fabric),
            remotes: self.remotes.briefs(&cfg),
        }
    }

    pub fn save_config(&self, c: &Config) -> Result<()> {
        let s = c.to_toml()?;
        let head = "# AutoRunners configuration. Edited by the AutoRunners app; hand edits are validated on load.\n# Thread split rationale and measurements: docs/THREADS.md\n\n";
        let tmp = self.cfg_path.with_extension("toml.tmp");
        std::fs::write(&tmp, format!("{head}{s}"))?;
        std::fs::rename(&tmp, &self.cfg_path)?;
        Ok(())
    }
}

#[cfg(test)]
mod streak_tests {
    use super::infra_streak;
    #[test]
    fn quarantines_after_n_consecutive_infra_failures() {
        assert_eq!(infra_streak(0, false, 2), (1, false));
        assert_eq!(infra_streak(1, false, 2), (2, true));
        assert_eq!(infra_streak(2, false, 2), (3, true));
    }
    #[test]
    fn supervisor_kills_do_not_count() {
        assert_eq!(infra_streak(1, true, 2), (1, false));
    }
    #[test]
    fn zero_disables_quarantine() {
        assert_eq!(infra_streak(9, false, 0), (10, false));
    }
}

/// Pause, stop and remove must reach a slot whatever it is doing. A slot task subscribes to its desired state
/// only while it waits or listens: during prepare, the health check and registration nothing is subscribed.
#[cfg(test)]
mod pause_tests {
    use super::*;

    fn daemon(dir: &std::path::Path) -> (D, Config) {
        let cfg = Config::from_toml(include_str!("../../ar-core/fixtures/reference.toml")).unwrap();
        let d = Daemon::new(cfg.clone(), dir.join("c.toml"), dir.into(), "t".into());
        (d, cfg)
    }

    #[test]
    fn a_pause_is_kept_when_nothing_is_subscribed() {
        let tmp = tempfile::tempdir().unwrap();
        let (d, cfg) = daemon(tmp.path());
        let p = plan(&cfg).remove(0);
        let s = Daemon::new_slot(d.ctx_for(&cfg, &p), Desired::Run, 0);
        d.slots.write().insert(p.name.clone(), s.clone());
        assert_eq!(d.set_desired(Some(&p.pool), Desired::PauseNow), 1);
        assert_eq!(*s.desired.borrow(), Desired::PauseNow);
    }

    #[test]
    fn a_listener_sees_a_pause_sent_before_it_subscribed() {
        let tmp = tempfile::tempdir().unwrap();
        let (d, cfg) = daemon(tmp.path());
        let p = plan(&cfg).remove(0);
        let s = Daemon::new_slot(d.ctx_for(&cfg, &p), Desired::Run, 0);
        s.desired.send_replace(Desired::PauseNow);
        let rx = s.follow_desired();
        assert!(rx.has_changed().unwrap(), "changed() must return at once");
        assert_eq!(*rx.borrow(), Desired::PauseNow);
    }

    #[test]
    fn new_slots_of_a_paused_pool_start_paused() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("paused-pools"), "td-win").unwrap();
        let (d, _) = daemon(tmp.path());
        // Never driven: a current-thread runtime runs tasks only inside `block_on`, so no slot task starts and
        // nothing touches a real work dir, distro or forge. Do not add an await here.
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let _in_rt = rt.enter();
        d.reconcile(Desired::Run);
        let slots = d.slots.read();
        assert!(slots.values().any(|s| s.status.read().pool == "td-win"));
        for s in slots.values() {
            let (name, pool) = {
                let st = s.status.read();
                (st.name.clone(), st.pool.clone())
            };
            let want = if pool == "td-win" {
                Desired::PauseNow
            } else {
                Desired::Run
            };
            assert_eq!(*s.desired.borrow(), want, "{name}");
        }
    }
}

/// The allocator wired to real slots: a real Daemon, real Windows job objects holding real processes.
#[cfg(all(test, windows))]
mod alloc_live_tests {
    use super::*;
    use ar_core::config::AllocMode;

    fn popcount(m: u64) -> usize {
        m.count_ones() as usize
    }

    #[tokio::test]
    async fn busy_slots_borrow_idle_cpus_live_and_hand_them_back() {
        let mut cfg =
            Config::from_toml(include_str!("../../ar-core/fixtures/reference.toml")).unwrap();
        cfg.budget.windows_cpu_base = 0;
        let tmp = tempfile::tempdir().unwrap();
        let d = Daemon::new(
            cfg.clone(),
            tmp.path().join("c.toml"),
            tmp.path().into(),
            "t".into(),
        );
        if d.host_cpus < 12 {
            return; // needs room for two 3-thread homes plus something to borrow
        }
        let mut kids = vec![];
        let mut procs = vec![];
        for p in plan(&cfg) {
            let ctx = d.ctx_for(&cfg, &p);
            let s = Daemon::new_slot(ctx, Desired::Run, 0);
            if cfg.pool(&p.pool).unwrap().platform != ar_core::config::Platform::Windows {
                // WSL slots exist but are not running: they lend their threads and are never re-pinned.
                d.slots.write().insert(p.name.clone(), s);
                continue;
            }
            let job = Arc::new(
                crate::win::Job::new(
                    &format!(
                        r"Local\AutoRunners-livetest-{}-{}",
                        std::process::id(),
                        p.name
                    ),
                    ar_core::config::affinity_mask(&p.cpus),
                    512 << 20,
                )
                .unwrap(),
            );
            let ch = std::process::Command::new("ping")
                .args(["-n", "60", "127.0.0.1"])
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            job.assign_pid(ch.id()).unwrap();
            kids.push(job.clone());
            procs.push(ch);
            *s.job.lock() = Some(job);
            s.status.write().state = SlotState::Idle;
            d.slots.write().insert(p.name.clone(), s);
        }
        // The live config has at least the two Windows pools this test re-pins; more may exist.
        assert!(kids.len() >= 2);
        let td = d.slots.read()["ar-shivati-td-win-1"].clone();
        let smn = d.slots.read()["ar-shivati-smn-win-1"].clone();
        let aff = |s: &Slot| popcount(s.job.lock().as_ref().unwrap().limits().0);

        // Nothing busy: everyone stays on their minimum.
        d.rebalance().await;
        assert_eq!((aff(&td), aff(&smn)), (3, 3));

        // td-win runs a job: it borrows smn-win's idle threads and the spare one (3 + 3 + 1), live.
        td.status.write().state = SlotState::Busy;
        d.rebalance().await;
        assert_eq!(aff(&td), 7);
        assert_eq!(td.status.read().threads, 7);
        assert_eq!(td.status.read().threads_min, 3);
        assert_eq!(aff(&smn), 3, "the idle slot keeps its own set");
        let td_mask = td.job.lock().as_ref().unwrap().limits().0;

        // smn-win gets a job: it has its 3 back at once, td-win lost exactly those.
        smn.status.write().state = SlotState::Busy;
        d.rebalance().await;
        let (a, b) = (
            td.job.lock().as_ref().unwrap().limits().0,
            smn.job.lock().as_ref().unwrap().limits().0,
        );
        assert_eq!(a & b, 0, "busy slots never share a CPU");
        assert!(popcount(b) >= 3 && popcount(a) >= 3);
        assert!(b & 0b111000 == 0b111000, "smn-win has its home back: {b:b}");
        assert_eq!(a & 0b111000, 0);
        assert!(
            popcount(a) + popcount(b) <= 7,
            "budget: 6 minimum + 1 spare"
        );
        assert_ne!(a, td_mask);

        // Static mode: everything returns to the fixed split.
        d.cfg.write().allocation.mode = AllocMode::Static;
        d.rebalance().await;
        assert_eq!((aff(&td), aff(&smn)), (3, 3));
        assert_eq!(td.status.read().cpus, "0-2");
        assert_eq!(smn.status.read().cpus, "3-5");

        // A failing apply keeps the old set and never panics: drop the job object of one slot.
        d.cfg.write().allocation.mode = AllocMode::Dynamic;
        *td.job.lock() = None;
        td.status.write().state = SlotState::Busy;
        smn.status.write().state = SlotState::Idle;
        d.rebalance().await;
        assert_eq!(td.status.read().threads, 3, "old set kept");
        assert!(td.apply_fail.lock().is_some());
        for j in kids {
            j.terminate();
        }
        for mut c in procs {
            let _ = c.wait();
        }
    }

    #[test]
    fn targets_follow_the_mode_and_launch_env_sees_what_a_job_would_get() {
        let cfg = Config::from_toml(include_str!("../../ar-core/fixtures/reference.toml")).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let d = Daemon::new(
            cfg.clone(),
            tmp.path().join("c.toml"),
            tmp.path().into(),
            "t".into(),
        );
        for p in plan(&cfg) {
            let s = Daemon::new_slot(d.ctx_for(&cfg, &p), Desired::Run, 0);
            s.status.write().state = SlotState::Idle;
            d.slots.write().insert(p.name.clone(), s);
        }
        let homes: BTreeMap<_, _> = plan(&cfg).into_iter().map(|p| (p.name, p.cpus)).collect();
        // All idle: the sets are the homes.
        assert_eq!(d.alloc_targets(None), homes);
        // A job starting on td-linux-1 would see more than its minimum in its environment.
        let s = d.slots.read()["ar-shivati-td-linux-1"].clone();
        let ctx = s.ctx.read().clone();
        let lc = d.launch_ctx(&s, &ctx);
        let n = lc.env()["CARGO_BUILD_JOBS"].parse::<u32>().unwrap();
        assert!(
            n > 3 && n <= 6,
            "{n}: borrows idle WSL threads, capped by max_threads_per_runner"
        );
        assert_eq!(
            lc.plan.cpus, ctx.plan.cpus,
            "the pin itself stays the home set"
        );
        assert!(lc.dynamic && backend::wsl_pin(&lc).starts_with("cg:"));
        // Static mode: today's behaviour exactly.
        d.cfg.write().allocation.mode = ar_core::config::AllocMode::Static;
        let mut ctx = ctx;
        ctx.dynamic = false;
        let lc = d.launch_ctx(&s, &ctx);
        assert_eq!(lc.env()["CARGO_BUILD_JOBS"], "3");
        assert_eq!(backend::wsl_pin(&lc), "0-2");
        assert_eq!(d.alloc_targets(None), homes);
    }
}
