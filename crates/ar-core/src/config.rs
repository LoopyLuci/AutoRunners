//! The AutoRunners configuration file (TOML): repos, pools, labels, counts and thread/RAM budgets.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Config {
    pub host: Host,
    pub budget: Budget,
    #[serde(default)]
    pub recovery: Recovery,
    #[serde(default)]
    pub health: Health,
    #[serde(default)]
    pub interfaces: Interfaces,
    #[serde(default, skip_serializing_if = "Fabric::is_default")]
    pub fabric: Fabric,
    #[serde(default)]
    pub allocation: Allocation,
    /// Other hosts whose own autorunnersd this one reaches (docs/MULTI-HOST.md).
    #[serde(default, rename = "remote", skip_serializing_if = "Vec::is_empty")]
    pub remotes: Vec<Remote>,
    #[serde(default, rename = "repo")]
    pub repos: Vec<Repo>,
    #[serde(default, rename = "pool")]
    pub pools: Vec<Pool>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Host {
    /// Short machine name used in runner names: ar-<name>-<pool>-<n>.
    pub name: String,
    /// actions/runner version installed into every slot (self-update is disabled; AutoRunners updates it).
    pub runner_version: String,
    #[serde(default = "d_gh")]
    pub gh: String,
    /// The `devplat` executable used by DevPlat pools on Windows (full path on this machine).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub devplat_windows: Option<String>,
    /// The `devplat` executable used by DevPlat pools in WSL (full path inside the distro).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub devplat_wsl: Option<String>,
}
fn d_gh() -> String {
    "gh".into()
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Budget {
    /// Hard cap on CPU threads across every AutoRunners runner.
    pub max_threads: u32,
    /// Cap on the sum of per-runner memory limits (MB).
    pub max_memory_mb: u64,
    /// First host logical CPU given to Windows runners (affinity masks are consecutive from here).
    #[serde(default = "d_wbase")]
    pub windows_cpu_base: u32,
    /// vCPUs and memory of the shared WSL2 VM (from %USERPROFILE%\.wslconfig). Linux pools must fit inside.
    pub wsl_vm_processors: u32,
    pub wsl_vm_memory_mb: u64,
}
fn d_wbase() -> u32 {
    12
}

/// How CPU threads are handed to runner slots.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum AllocMode {
    /// Every slot keeps its own fixed CPUs (`threads_per_runner`) for ever.
    Static,
    /// `threads_per_runner` is a guaranteed minimum; CPUs of idle slots are lent to busy ones (see `alloc`).
    #[default]
    Dynamic,
}

/// `[allocation]`: dynamic thread allocation between slots (docs/THREADS.md).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Allocation {
    pub mode: AllocMode,
    /// Seconds between periodic rebalances (job start/finish also rebalances at once).
    pub tick_secs: u64,
}
impl Default for Allocation {
    fn default() -> Self {
        Self {
            mode: AllocMode::Dynamic,
            tick_secs: 5,
        }
    }
}
impl Allocation {
    pub fn is_dynamic(&self) -> bool {
        self.mode == AllocMode::Dynamic
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Recovery {
    pub auto_rerun: bool,
    /// A run is re-run only while its run_attempt is below this (3 = at most two automatic re-runs).
    pub max_run_attempts: u32,
    pub poll_secs: u64,
    /// Consecutive infrastructure failures on one runner before it is quarantined.
    pub quarantine_after: u32,
    pub lookback_hours: i64,
}
impl Default for Recovery {
    fn default() -> Self {
        Self {
            auto_rerun: true,
            max_run_attempts: 3,
            poll_secs: 60,
            quarantine_after: 2,
            lookback_hours: 12,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Health {
    pub min_free_disk_gb: u64,
    /// A full check (real cargo build through the slot environment) runs at start, after wake,
    /// after an infra failure, and at least this often.
    pub full_check_every_mins: u64,
}
impl Default for Health {
    fn default() -> Self {
        Self {
            min_free_disk_gb: 15,
            full_check_every_mins: 120,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Interfaces {
    pub bind: String,
    pub rest: bool,
    pub mcp_http: bool,
    pub a2a: bool,
    /// Agent Communication Protocol (BeeAI lineage, agent-to-agent REST). Not the Agent Client Protocol.
    pub acp_comm: bool,
}
impl Default for Interfaces {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:47800".into(),
            rest: true,
            mcp_http: true,
            a2a: true,
            acp_comm: true,
        }
    }
}

/// Optional registration with a local ComputeFabric node (`cfd`) as a process service named `autorunners`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct Fabric {
    pub enabled: bool,
    /// The node's API address, such as http://127.0.0.1:7878.
    pub url: String,
    /// A file holding an API token for the node (read on every call, never logged). Empty: no token is sent.
    pub token_file: String,
    /// Pin the service to this node (a node id or name). Empty: the node you registered with chooses.
    pub node: String,
    /// The program to register. Empty: this daemon's own executable. It must be listed in the node's `worker.programs`.
    pub program: String,
}
impl Fabric {
    pub fn is_default(&self) -> bool {
        *self == Fabric::default()
    }
    /// Problems that stop a registration from working. A disabled section is never a problem.
    pub fn problems(&self) -> Vec<String> {
        let mut e = Vec::new();
        if self.enabled && !(self.url.starts_with("http://") || self.url.starts_with("https://")) {
            e.push("fabric.url must start with http:// or https://".into());
        }
        e
    }
}

/// `[[remote]]`: another host that runs its own autorunnersd. Runners run where the work happens, so this host never
/// runs a remote host's slots: it only reads that daemon's status, jobs and events and forwards operations to it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Remote {
    /// The remote's `host.name` (also what `host=` selects in operations and what a pool's `host` names).
    pub name: String,
    /// The remote daemon's REST address as seen from here. With `ssh` set it is the local end of the tunnel,
    /// so it must be a loopback address with a port, such as http://127.0.0.1:47801.
    pub url: String,
    /// An ssh host alias (from ~/.ssh/config). When set, this daemon keeps `ssh -N -L <url's host:port>:<remote_bind>`
    /// running to that host: no firewall rule is needed on either machine because the remote only binds loopback.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ssh: String,
    /// The remote daemon's `interfaces.bind` as seen on the remote itself (the tunnel's far end).
    #[serde(default = "d_remote_bind")]
    pub remote_bind: String,
    /// A file holding the remote daemon's API token (its `api-token`; read on every call, never logged).
    pub token_file: String,
    #[serde(default = "d_true")]
    pub enabled: bool,
}
fn d_remote_bind() -> String {
    "127.0.0.1:47800".into()
}
impl Remote {
    /// `host:port` of the local end, taken from `url`.
    pub fn local_addr(&self) -> Option<String> {
        let rest = self
            .url
            .strip_prefix("http://")
            .or_else(|| self.url.strip_prefix("https://"))?;
        let hp = rest.split('/').next()?;
        let (h, p) = hp.rsplit_once(':')?;
        (!h.is_empty() && p.parse::<u16>().is_ok()).then(|| hp.to_string())
    }
    pub fn problems(&self) -> Vec<String> {
        let mut e = Vec::new();
        let n = &self.name;
        if !valid_host_name(n) {
            e.push(format!(
                "remote '{n}': name must be lowercase letters, digits, dashes (max 24)"
            ));
        }
        if !(self.url.starts_with("http://") || self.url.starts_with("https://")) {
            e.push(format!(
                "remote '{n}': url must start with http:// or https://"
            ));
        }
        if self.token_file.trim().is_empty() {
            e.push(format!("remote '{n}': token_file is required"));
        }
        if !self.ssh.is_empty() {
            if self.ssh.starts_with('-') || self.ssh.chars().any(|c| c.is_whitespace()) {
                e.push(format!(
                    "remote '{n}': ssh must be a host alias (no spaces, no leading dash)"
                ));
            }
            match self.local_addr() {
                Some(a)
                    if a.starts_with("127.0.0.1:")
                        || a.starts_with("localhost:")
                        || a.starts_with("[::1]:") => {}
                _ => e.push(format!(
                    "remote '{n}': with ssh the url must be a loopback address with a port (the tunnel's local end)"
                )),
            }
            if !self.remote_bind.contains(':')
                || self.remote_bind.chars().any(|c| c.is_whitespace())
            {
                e.push(format!("remote '{n}': remote_bind must be host:port"));
            }
        }
        e
    }
}

/// Host and remote names: the same shape as a pool id, because they appear in runner names.
pub fn valid_host_name(n: &str) -> bool {
    let b = n.as_bytes();
    !b.is_empty()
        && b.len() <= 24
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Repo {
    /// GitHub: owner/name. DevPlat: any short id for this forge (used in pool config, logs and the job list).
    pub slug: String,
    #[serde(default = "d_true")]
    pub enabled: bool,
    /// Which forge hosts this repo. GitHub when omitted.
    #[serde(default)]
    pub forge: ForgeKind,
    /// DevPlat only: the server's address, such as https://devplat.example.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// DevPlat only: a file holding the runner pool's credential (read by the `devplat` runner, never logged).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_file: Option<String>,
    /// DevPlat only: the name of the runner pool on the DevPlat server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ForgeKind {
    #[default]
    Github,
    Devplat,
}
impl Repo {
    pub fn github(slug: &str) -> Self {
        Self {
            slug: slug.into(),
            enabled: true,
            forge: ForgeKind::Github,
            url: None,
            credential_file: None,
            pool: None,
        }
    }
}

/// Names a DevPlat pool or label may have (mirrors the server's rule).
pub fn devplat_name_ok(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 40
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}
fn d_true() -> bool {
    true
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Windows,
    Wsl,
}

/// live: registered with the labels real workflows ask for. probe: registered only with
/// `autorunners-probe` + its own name (no default labels), so it can run smoke jobs but never real ones.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Live,
    Probe,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Pool {
    pub id: String,
    /// The host this pool belongs to. Omitted: whichever host's config holds it. When set it must equal `host.name`,
    /// so a config copied to the wrong machine is refused instead of silently running there. Move a pool with the
    /// `pool_move` operation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub repo: String,
    pub platform: Platform,
    #[serde(default = "d_true")]
    pub enabled: bool,
    pub mode: Mode,
    pub count: u32,
    /// Guaranteed minimum threads of every slot in this pool. With `[allocation] mode = "static"` it is also the
    /// fixed size; with "dynamic" a busy slot may hold more (up to `max_threads_per_runner`).
    pub threads_per_runner: u32,
    /// Dynamic allocation: higher priority gets a larger share of the threads lent by idle slots (default 0).
    #[serde(default)]
    pub priority: i32,
    /// Dynamic allocation: most threads one busy slot may hold. Omitted: only the CPU pools limit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_threads_per_runner: Option<u32>,
    pub memory_mb_per_runner: u64,
    /// Extra labels on top of the defaults (self-hosted, OS, X64).
    #[serde(default)]
    pub labels: Vec<String>,
    /// Slot root: <root>\<n> on Windows, <root>/<n> inside the distro for WSL.
    pub root: String,
    #[serde(default)]
    pub distro: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default = "d_true")]
    pub sccache: bool,
    #[serde(default = "d_sc")]
    pub sccache_cache_gb: u32,
    #[serde(default)]
    pub sccache_port: u16,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}
fn d_sc() -> u32 {
    20
}

impl Pool {
    pub fn total_threads(&self) -> u32 {
        if self.enabled {
            self.count * self.threads_per_runner
        } else {
            0
        }
    }
    pub fn total_memory_mb(&self) -> u64 {
        if self.enabled {
            self.count as u64 * self.memory_mb_per_runner
        } else {
            0
        }
    }
    pub fn runner_name(&self, host: &str, n: u32) -> String {
        format!("ar-{}-{}-{}", host.to_lowercase(), self.id, n)
    }
    pub fn labels_for(&self, host: &str, n: u32) -> (Vec<String>, bool) {
        self.labels_for_name(host, &self.runner_name(host, n))
    }
    /// Labels for a registration under `name`: the slot's own name, or a fresh one from [`pick_runner_name`].
    pub fn labels_for_name(&self, host: &str, name: &str) -> (Vec<String>, bool) {
        let name = name.to_string();
        match self.mode {
            Mode::Probe => (vec!["autorunners-probe".into(), name], true),
            Mode::Live => {
                let mut l: Vec<String> = vec!["autorunners".into(), host.to_lowercase(), name];
                for x in &self.labels {
                    if !l.contains(x) {
                        l.push(x.clone());
                    }
                }
                (l, false)
            }
        }
    }
}

impl Config {
    pub fn from_toml(s: &str) -> anyhow::Result<Self> {
        Ok(toml::from_str(s)?)
    }
    pub fn to_toml(&self) -> anyhow::Result<String> {
        Ok(toml::to_string_pretty(self)?)
    }
    pub fn total_threads(&self) -> u32 {
        self.pools
            .iter()
            .filter(|p| self.repo_enabled(&p.repo))
            .map(|p| p.total_threads())
            .sum()
    }
    pub fn total_memory_mb(&self) -> u64 {
        self.pools
            .iter()
            .filter(|p| self.repo_enabled(&p.repo))
            .map(|p| p.total_memory_mb())
            .sum()
    }
    pub fn repo_enabled(&self, slug: &str) -> bool {
        self.repos.iter().any(|r| r.slug == slug && r.enabled)
    }
    pub fn repo(&self, slug: &str) -> Option<&Repo> {
        self.repos.iter().find(|r| r.slug == slug)
    }
    pub fn forge_of(&self, slug: &str) -> ForgeKind {
        self.repo(slug).map(|r| r.forge).unwrap_or_default()
    }
    pub fn remote(&self, name: &str) -> Option<&Remote> {
        self.remotes
            .iter()
            .find(|r| r.name.eq_ignore_ascii_case(name))
    }
    pub fn pool(&self, id: &str) -> Option<&Pool> {
        self.pools.iter().find(|p| p.id == id)
    }

    /// Every rule a config must satisfy before the supervisor accepts it. Returns all problems, not just the first.
    pub fn validate(&self, host_logical_cpus: u32) -> Vec<String> {
        let mut e = Vec::new();
        if self.budget.max_threads == 0 {
            e.push("budget.max_threads must be > 0".into());
        }
        if self.allocation.tick_secs == 0 || self.allocation.tick_secs > 3600 {
            e.push("allocation.tick_secs must be 1..=3600".into());
        }
        let t = self.total_threads();
        if t > self.budget.max_threads {
            e.push(format!(
                "pools guarantee {t} threads (sum of minimums), over the budget of {}",
                self.budget.max_threads
            ));
        }
        let m = self.total_memory_mb();
        if m > self.budget.max_memory_mb {
            e.push(format!(
                "pools reserve {m} MB, over the budget of {} MB",
                self.budget.max_memory_mb
            ));
        }
        e.extend(self.fabric.problems());
        let mut rnames = BTreeSet::new();
        let mut raddrs = BTreeSet::new();
        for r in &self.remotes {
            e.extend(r.problems());
            if r.name.eq_ignore_ascii_case(&self.host.name) {
                e.push(format!(
                    "remote '{}' has this host's own name; a remote is another machine",
                    r.name
                ));
            }
            if !rnames.insert(r.name.to_lowercase()) {
                e.push(format!("duplicate remote '{}'", r.name));
            }
            if let Some(a) = r.local_addr() {
                if a == self.interfaces.bind {
                    e.push(format!(
                        "remote '{}': url {} is this daemon's own bind address",
                        r.name, r.url
                    ));
                }
                if !raddrs.insert(a) {
                    e.push(format!(
                        "remote '{}': url {} is already used by another remote",
                        r.name, r.url
                    ));
                }
            }
        }
        let mut ids = BTreeSet::new();
        let mut roots = BTreeSet::new();
        let mut ports: BTreeSet<(String, u32, u32)> = BTreeSet::new();
        let mut win_threads = 0;
        let mut wsl: BTreeMap<String, (u32, u64)> = BTreeMap::new();
        let re = regex::Regex::new(r"^[a-z0-9][a-z0-9-]{0,23}$").unwrap();
        for r in &self.repos {
            match r.forge {
                ForgeKind::Github => {
                    if r.slug.split('/').count() != 2 || r.slug.contains(' ') {
                        e.push(format!("repo '{}' must be owner/name", r.slug));
                    }
                }
                ForgeKind::Devplat => {
                    if r.slug.is_empty() || r.slug.contains(' ') {
                        e.push(format!(
                            "devplat repo '{}': slug must be a short id without spaces",
                            r.slug
                        ));
                    }
                    match r.url.as_deref() {
                        Some(u) if u.starts_with("http://") || u.starts_with("https://") => {}
                        _ => e.push(format!(
                            "devplat repo '{}': url must start with http:// or https://",
                            r.slug
                        )),
                    }
                    match r.credential_file.as_deref() {
                        Some(f) if !f.trim().is_empty() => {}
                        _ => e.push(format!(
                            "devplat repo '{}': credential_file is required",
                            r.slug
                        )),
                    }
                    match r.pool.as_deref() {
                        Some(p) if devplat_name_ok(p) => {}
                        _ => e.push(format!("devplat repo '{}': pool must be the DevPlat pool name (letters, digits, '-', '_', '.')", r.slug)),
                    }
                }
            }
        }
        for (field, v, win) in [
            ("host.devplat_windows", &self.host.devplat_windows, true),
            ("host.devplat_wsl", &self.host.devplat_wsl, false),
        ] {
            if let Some(path) = v {
                let ok = if win {
                    path.len() > 3 && (path.as_bytes()[1] == b':' || path.starts_with("\\\\"))
                } else {
                    path.starts_with('/')
                };
                if !ok {
                    e.push(format!(
                        "{field} must be a full path ({})",
                        if win {
                            r"like C:\tools\devplat.exe"
                        } else {
                            "like /usr/local/bin/devplat"
                        }
                    ));
                }
            }
        }
        for p in &self.pools {
            if !re.is_match(&p.id) {
                e.push(format!(
                    "pool id '{}' must be lowercase letters, digits, dashes (max 24)",
                    p.id
                ));
            }
            if let Some(h) = &p.host {
                if !h.eq_ignore_ascii_case(&self.host.name) {
                    let hint = if self.remotes.iter().any(|r| r.name.eq_ignore_ascii_case(h)) {
                        " (use the pool_move operation to move a pool to that host)"
                    } else {
                        ""
                    };
                    e.push(format!(
                        "pool '{}': host '{h}' is not this host ('{}'){hint}",
                        p.id, self.host.name
                    ));
                }
            }
            if !ids.insert(p.id.clone()) {
                e.push(format!("duplicate pool id '{}'", p.id));
            }
            if !self.repos.iter().any(|r| r.slug == p.repo) {
                e.push(format!(
                    "pool '{}' uses repo '{}', which is not in [[repo]]",
                    p.id, p.repo
                ));
            }
            if p.count > 16 {
                e.push(format!("pool '{}': count {} is over 16", p.id, p.count));
            }
            if p.enabled && p.count > 0 && p.threads_per_runner == 0 {
                e.push(format!("pool '{}': threads_per_runner must be > 0", p.id));
            }
            if let Some(mx) = p.max_threads_per_runner {
                if mx < p.threads_per_runner {
                    e.push(format!(
                        "pool '{}': max_threads_per_runner {mx} is below threads_per_runner {}",
                        p.id, p.threads_per_runner
                    ));
                }
            }
            if p.enabled && p.count > 0 && p.memory_mb_per_runner < 1024 {
                e.push(format!(
                    "pool '{}': memory_mb_per_runner must be >= 1024",
                    p.id
                ));
            }
            if !roots.insert(p.root.to_lowercase()) {
                e.push(format!(
                    "pool '{}': root {} is shared with another pool",
                    p.id, p.root
                ));
            }
            if p.sccache && p.sccache_port == 0 {
                e.push(format!("pool '{}': sccache needs a sccache_port", p.id));
            }
            // Slot n's cache server listens on sccache_port + n, so pools own the whole range.
            if p.sccache && p.sccache_port > 0 {
                let (lo, hi) = (
                    p.sccache_port as u32 + 1,
                    p.sccache_port as u32 + p.count.max(1),
                );
                if hi > 65535 {
                    e.push(format!(
                        "pool '{}': sccache ports {lo}-{hi} run past 65535",
                        p.id
                    ));
                }
                if let Some((oid, olo, ohi)) = ports.iter().find(|(_, a, b)| lo <= *b && *a <= hi) {
                    e.push(format!(
                        "pool '{}': sccache ports {lo}-{hi} overlap pool '{oid}' ({olo}-{ohi})",
                        p.id
                    ));
                }
                ports.insert((p.id.clone(), lo, hi));
            }
            for l in &p.labels {
                if l.is_empty() || l.contains(',') || l.contains(' ') {
                    e.push(format!("pool '{}': bad label '{l}'", p.id));
                }
            }
            if !self.repo_enabled(&p.repo) {
                continue;
            }
            if self.forge_of(&p.repo) == ForgeKind::Devplat && p.enabled && p.count > 0 {
                let (field, set) = match p.platform {
                    Platform::Windows => ("host.devplat_windows", &self.host.devplat_windows),
                    Platform::Wsl => ("host.devplat_wsl", &self.host.devplat_wsl),
                };
                if set.is_none() {
                    e.push(format!(
                        "pool '{}': DevPlat pools need {field} (the devplat executable)",
                        p.id
                    ));
                }
            }
            match p.platform {
                Platform::Windows => win_threads += p.total_threads(),
                Platform::Wsl => {
                    let d = match &p.distro {
                        Some(d) => d.clone(),
                        None => {
                            e.push(format!("pool '{}': wsl pools need distro", p.id));
                            continue;
                        }
                    };
                    if p.user.is_none() {
                        e.push(format!("pool '{}': wsl pools need user", p.id));
                    }
                    let x = wsl.entry(d).or_default();
                    x.0 += p.total_threads();
                    x.1 += p.total_memory_mb();
                }
            }
        }
        if host_logical_cpus > 0 && self.budget.windows_cpu_base + win_threads > host_logical_cpus {
            e.push(format!(
                "Windows pools need CPUs {}..{} but the host has {host_logical_cpus}",
                self.budget.windows_cpu_base,
                self.budget.windows_cpu_base + win_threads
            ));
        }
        let (wt, wm): (u32, u64) = wsl.values().fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
        if wt > self.budget.wsl_vm_processors {
            e.push(format!(
                "WSL pools need {wt} vCPUs; the WSL VM has {}",
                self.budget.wsl_vm_processors
            ));
        }
        if wm > self.budget.wsl_vm_memory_mb {
            e.push(format!(
                "WSL pools reserve {wm} MB; the WSL VM has {} MB",
                self.budget.wsl_vm_memory_mb
            ));
        }
        e
    }
}

/// The slot a registered runner name belongs to: `ar-h-pool-1` and the fresh-registration names
/// `ar-h-pool-1.r2`, `.r3`, ... all belong to slot `ar-h-pool-1`.
pub fn slot_of_runner(runner: &str) -> &str {
    match runner.rsplit_once(".r") {
        Some((slot, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => slot,
        _ => runner,
    }
}

/// The name a slot registers under. GitHub keeps a runner (and its session) whose listener was killed, and a
/// runner it still thinks is busy cannot be deleted; registering the same name again with `--replace` then
/// gets the same id and the same stuck session. So a name whose old registration could not be removed
/// (`stuck`) is skipped and the slot registers under a fresh one: `<slot>`, then `<slot>.r2`, `.r3`, ...
pub fn pick_runner_name(slot: &str, stuck: &BTreeSet<String>) -> String {
    if !stuck.contains(slot) {
        return slot.to_string();
    }
    (2u32..)
        .map(|n| format!("{slot}.r{n}"))
        .find(|c| !stuck.contains(c))
        .unwrap()
}

/// CPU assignment for one slot: host logical CPUs (Windows) or VM vCPUs (WSL).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SlotPlan {
    pub pool: String,
    pub n: u32,
    pub name: String,
    pub cpus: Vec<u32>,
    pub memory_mb: u64,
}

/// Deterministic CPU plan: every slot's guaranteed minimum, its "home" CPUs. Windows slots get consecutive host
/// CPUs from windows_cpu_base; WSL slots get consecutive vCPUs from 0 inside their distro's VM (all distros share
/// one VM, so the counter is global). Static mode pins slots here for ever; dynamic mode starts from it.
pub fn plan(cfg: &Config) -> Vec<SlotPlan> {
    let mut out = Vec::new();
    let mut win = cfg.budget.windows_cpu_base;
    let mut vm = 0u32;
    for p in &cfg.pools {
        if !p.enabled || !cfg.repo_enabled(&p.repo) {
            continue;
        }
        for n in 1..=p.count {
            let base = match p.platform {
                Platform::Windows => &mut win,
                Platform::Wsl => &mut vm,
            };
            let cpus: Vec<u32> = (*base..*base + p.threads_per_runner).collect();
            *base += p.threads_per_runner;
            out.push(SlotPlan {
                pool: p.id.clone(),
                n,
                name: p.runner_name(&cfg.host.name, n),
                cpus,
                memory_mb: p.memory_mb_per_runner,
            });
        }
    }
    out
}

pub fn cpu_list(c: &[u32]) -> String {
    match (c.first(), c.last()) {
        (Some(a), Some(b)) if (b - a) as usize + 1 == c.len() => format!("{a}-{b}"),
        _ => c
            .iter()
            .map(|x| x.to_string())
            .collect::<Vec<_>>()
            .join(","),
    }
}
pub fn affinity_mask(c: &[u32]) -> u64 {
    c.iter().fold(0u64, |m, x| m | (1u64 << x))
}
