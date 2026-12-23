//! Platform backends for one runner slot: Windows (job object) and WSL (systemd scope + taskset).
use crate::github::hidden;
use anyhow::{anyhow, bail, Context, Result};
use ar_core::config::{cpu_list, Platform, Pool, SlotPlan};
use ar_core::model::{CheckResult, HealthReport};
use chrono::Utc;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};

pub const SLOT_SH: &str = include_str!("../../../pools/wsl/slot.sh");
pub const PROVISION_SH: &str = include_str!("../../../pools/wsl/provision.sh");

/// Where a DevPlat pool's slots take their jobs from.
#[derive(Clone, Debug, PartialEq)]
pub struct DevplatCtx {
    pub url: String,
    /// The pool's name on the DevPlat server.
    pub pool: String,
    pub credential_file: String,
    /// The `devplat` executable for this slot's platform (`host.devplat_windows` / `host.devplat_wsl`).
    pub exe: String,
}

impl DevplatCtx {
    pub fn for_pool(cfg: &ar_core::config::Config, pool: &Pool) -> Option<Self> {
        let r = cfg.repo(&pool.repo)?;
        if r.forge != ar_core::config::ForgeKind::Devplat {
            return None;
        }
        let exe = match pool.platform {
            Platform::Windows => cfg.host.devplat_windows.clone(),
            Platform::Wsl => cfg.host.devplat_wsl.clone(),
        }?;
        Some(Self {
            url: r.url.clone()?,
            pool: r.pool.clone()?,
            credential_file: r.credential_file.clone()?,
            exe,
        })
    }
}

/// A Windows path as seen from inside WSL (`C:\x\y` -> `/mnt/c/x/y`); other paths are returned unchanged.
pub fn wsl_path(p: &str) -> String {
    let b = p.as_bytes();
    if b.len() > 2 && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/') && b[0].is_ascii_alphabetic()
    {
        format!(
            "/mnt/{}/{}",
            (b[0] as char).to_ascii_lowercase(),
            p[3..].replace('\\', "/")
        )
    } else {
        p.to_string()
    }
}

#[derive(Clone)]
pub struct SlotCtx {
    /// Set when the pool's repo lives on DevPlat: the slot runs `devplat runner --claim` instead of a GitHub listener.
    pub devplat: Option<DevplatCtx>,
    pub pool: Pool,
    pub plan: SlotPlan,
    pub host: String,
    pub runner_version: String,
    pub min_free_gb: u64,
    /// `[allocation] mode = "dynamic"`: WSL slots are pinned through their cgroup's cpuset (re-writable while a
    /// job runs) instead of a fixed `taskset`. A change restarts the slot after its current job.
    pub dynamic: bool,
    /// Set on the copy used to start a listener: the CPUs a job on this slot may get right now. The job
    /// environment (`CARGO_BUILD_JOBS`, ...) is sized from it; the pin itself stays `plan.cpus`.
    pub env_cpus: Option<Vec<u32>>,
}

impl SlotCtx {
    pub fn base(&self) -> String {
        match self.pool.platform {
            Platform::Windows => Path::new(&self.pool.root)
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| r"C:\ar".into()),
            Platform::Wsl => self
                .pool
                .root
                .rsplit_once('/')
                .map(|x| x.0.to_string())
                .unwrap_or_else(|| "/opt/ar".into()),
        }
    }
    pub fn dir(&self) -> String {
        match self.pool.platform {
            Platform::Windows => format!(r"{}\{}", self.pool.root, self.plan.n),
            Platform::Wsl => format!("{}/{}", self.pool.root, self.plan.n),
        }
    }
    pub fn unit(&self) -> String {
        self.plan.name.clone()
    }
    pub fn threads(&self) -> u32 {
        self.plan.cpus.len() as u32
    }
    pub fn sccache_port(&self) -> u16 {
        self.pool.sccache_port + self.plan.n as u16
    }
    pub fn distro(&self) -> &str {
        self.pool.distro.as_deref().unwrap_or("td-ci")
    }
    pub fn user(&self) -> &str {
        self.pool.user.as_deref().unwrap_or("gh-runner")
    }
    /// The rustup home `provision` installs toolchains into, common to this platform's slots.
    pub fn shared_rustup_home(&self) -> String {
        match self.pool.platform {
            Platform::Windows => format!(r"{}\rust\rustup", self.base()),
            Platform::Wsl => format!("/home/{}/.rustup", self.user()),
        }
    }
    /// This slot's own rustup home, or `None` when the pool sets `RUSTUP_HOME` itself.
    ///
    /// Jobs run `rustup default <toolchain>` (dtolnay/rust-toolchain does), which writes into the rustup home:
    /// in a shared one, a job changes the toolchain of every job running beside it.
    pub fn slot_rustup_home(&self) -> Option<String> {
        if self.pool.env.contains_key("RUSTUP_HOME") {
            return None;
        }
        Some(match self.pool.platform {
            Platform::Windows => {
                format!(r"{}\rust\rustup-slots\{}", self.base(), self.plan.name)
            }
            Platform::Wsl => format!("{}/rustup-slots/{}", self.base(), self.plan.name),
        })
    }
    /// The cargo home `provision` installs into, common to this platform's slots.
    pub fn shared_cargo_home(&self) -> String {
        match self.pool.platform {
            Platform::Windows => format!(r"{}\rust\cargo", self.base()),
            Platform::Wsl => format!("/home/{}/.cargo", self.user()),
        }
    }
    /// This slot's own cargo home, or `None` when the pool sets `CARGO_HOME` itself.
    ///
    /// `Swatinem/rust-cache`'s post step deletes crate sources and the files that were in `bin` before the job: in a
    /// shared home, one job deletes what another is building with.
    pub fn slot_cargo_home(&self) -> Option<String> {
        if self.pool.env.contains_key("CARGO_HOME") {
            return None;
        }
        Some(match self.pool.platform {
            Platform::Windows => format!(r"{}\rust\cargo-slots\{}", self.base(), self.plan.name),
            Platform::Wsl => format!("{}/cargo-slots/{}", self.base(), self.plan.name),
        })
    }
    /// The arguments of `devplat runner` for one ephemeral claim (one job per slot life).
    pub fn devplat_args(&self) -> Option<Vec<String>> {
        let d = self.devplat.as_ref()?;
        let cred = match self.pool.platform {
            Platform::Windows => d.credential_file.clone(),
            Platform::Wsl => wsl_path(&d.credential_file),
        };
        let mut a: Vec<String> = [
            "runner",
            "--claim",
            "--server",
            &d.url,
            "--pool",
            &d.pool,
            "--credential-file",
            &cred,
            "--name",
            &self.plan.name,
        ]
        .iter()
        .map(|x| x.to_string())
        .collect();
        // Only the pool's own labels: DevPlat refuses labels its pool does not have, and our default
        // labels (autorunners, host, slot name) are GitHub routing labels.
        if !self.pool.labels.is_empty() {
            a.push("--labels".into());
            a.push(self.pool.labels.join(","));
        }
        a.push("--once".into());
        Some(a)
    }
    pub fn url(&self) -> String {
        format!("https://github.com/{}", self.pool.repo)
    }
    pub fn win_pkg(&self) -> PathBuf {
        PathBuf::from(format!(
            r"{}\pkg\actions-runner-win-x64-{}.zip",
            self.base(),
            self.runner_version
        ))
    }

    /// The environment every job in this slot sees. The thread split lives here.
    pub fn env(&self) -> BTreeMap<String, String> {
        let cpus = self.env_cpus.as_ref().unwrap_or(&self.plan.cpus);
        let n = cpus.len().to_string();
        let mut e = BTreeMap::new();
        for k in [
            "CARGO_BUILD_JOBS",
            "RUST_TEST_THREADS",
            "CMAKE_BUILD_PARALLEL_LEVEL",
            "NUMBER_OF_PROCESSORS",
        ] {
            e.insert(k.to_string(), n.clone());
        }
        e.insert("MAKEFLAGS".into(), format!("-j{n}"));
        e.insert("CARGO_INCREMENTAL".into(), "0".into());
        e.insert("AUTORUNNERS_SLOT".into(), self.plan.name.clone());
        e.insert("AUTORUNNERS_CPUS".into(), cpu_list(cpus));
        if let Some(home) = self.slot_rustup_home() {
            e.insert("RUSTUP_HOME".into(), home);
        }
        let d = self.dir();
        match self.pool.platform {
            Platform::Windows => {
                let b = self.base();
                let sys_path = std::env::var("PATH").unwrap_or_default();
                // Git Bash MUST come first: C:\Windows\System32\bash.exe is WSL's bash and mangles Windows paths.
                let keep: Vec<&str> = sys_path
                    .split(';')
                    .filter(|p| {
                        !p.is_empty()
                            && !p.to_lowercase().contains(r"\.cargo\bin")
                            && !p.to_lowercase().contains(r"\cargo\bin")
                            && !p.to_lowercase().starts_with(r"c:\ci\")
                    })
                    .collect();
                let cargo = self
                    .slot_cargo_home()
                    .unwrap_or_else(|| self.shared_cargo_home());
                let path = format!(
                    r"C:\Program Files\Git\bin;C:\Program Files\Git\usr\bin;{cargo}\bin;{b}\bin;{}",
                    keep.join(";")
                );
                e.insert("PATH".into(), path);
                e.insert("CARGO_HOME".into(), cargo);
                e.insert("TEMP".into(), format!(r"{d}\_tmp"));
                e.insert("TMP".into(), format!(r"{d}\_tmp"));
                e.insert("RUNNER_TOOL_CACHE".into(), format!(r"{d}\toolcache"));
                e.insert("AGENT_TOOLSDIRECTORY".into(), format!(r"{d}\toolcache"));
                e.insert("PSExecutionPolicyPreference".into(), "RemoteSigned".into());
                if self.pool.sccache {
                    e.insert("RUSTC_WRAPPER".into(), format!(r"{b}\bin\sccache.exe"));
                    e.insert(
                        "SCCACHE_DIR".into(),
                        format!(r"{b}\sccache\{}", self.plan.name),
                    );
                }
            }
            Platform::Wsl => {
                let cargo = match self.slot_cargo_home() {
                    Some(home) => {
                        e.insert("CARGO_HOME".into(), home.clone());
                        home
                    }
                    None => self.shared_cargo_home(),
                };
                e.insert(
                    "PATH".into(),
                    format!(
                        "{cargo}/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
                    ),
                );
                e.insert("LANG".into(), "C.UTF-8".into());
                e.insert("TMPDIR".into(), format!("{d}/_tmp"));
                e.insert("RUNNER_TOOL_CACHE".into(), format!("{d}/toolcache"));
                e.insert("AGENT_TOOLSDIRECTORY".into(), format!("{d}/toolcache"));
                if self.pool.sccache {
                    e.insert("RUSTC_WRAPPER".into(), "/usr/local/bin/sccache".into());
                    e.insert(
                        "SCCACHE_DIR".into(),
                        format!("{}/sccache/{}", self.base(), self.plan.name),
                    );
                }
            }
        }
        if self.pool.sccache {
            e.insert(
                "SCCACHE_SERVER_PORT".into(),
                self.sccache_port().to_string(),
            );
            e.insert(
                "SCCACHE_CACHE_SIZE".into(),
                format!(
                    "{}G",
                    (self.pool.sccache_cache_gb / self.pool.count.max(1)).max(2)
                ),
            );
            e.insert("SCCACHE_IDLE_TIMEOUT".into(), "0".into());
            // If the cache server ever fails, compile without it instead of failing the job.
            e.insert("SCCACHE_IGNORE_SERVER_IO_ERROR".into(), "1".into());
        }
        for (k, v) in &self.pool.env {
            e.insert(k.clone(), v.clone());
        }
        e
    }
    /// What `provision` runs in: a Windows slot's environment with the shared rustup and cargo homes, which it
    /// installs into, in place of the slot's own.
    fn provision_env(&self) -> BTreeMap<String, String> {
        let mut e = self.env();
        if self.slot_rustup_home().is_some() {
            e.insert("RUSTUP_HOME".into(), self.shared_rustup_home());
        }
        if let Some(home) = self.slot_cargo_home() {
            let shared = self.shared_cargo_home();
            if let Some(path) = e.get_mut("PATH") {
                *path = path.replace(&home, &shared);
            }
            e.insert("CARGO_HOME".into(), shared);
        }
        e
    }
    pub fn env_file(&self) -> String {
        self.env()
            .iter()
            .map(|(k, v)| format!("{k}={v}\n"))
            .collect()
    }
}

// ---------------------------------------------------------------- WSL helpers
pub async fn wsl(
    distro: &str,
    user: &str,
    args: &[&str],
    stdin: Option<&str>,
    timeout: u64,
) -> Result<(i32, String)> {
    let mut c = Command::new("wsl.exe");
    c.args(["-d", distro, "-u", user, "--exec"])
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    hidden(&mut c);
    let mut ch = c.spawn().context("wsl.exe")?;
    if let Some(s) = stdin {
        let mut i = ch.stdin.take().unwrap();
        i.write_all(s.replace('\r', "").as_bytes()).await?;
        drop(i);
    }
    let out = tokio::time::timeout(Duration::from_secs(timeout), ch.wait_with_output())
        .await
        .map_err(|_| anyhow!("wsl {} timed out", args.join(" ")))??;
    let mut s = String::from_utf8_lossy(&out.stdout).to_string();
    let er = String::from_utf8_lossy(&out.stderr);
    if !er.trim().is_empty() {
        s.push_str(&er);
    }
    Ok((out.status.code().unwrap_or(-1), s))
}
/// Install the slot helper and provisioning scripts from this build into the distro.
pub async fn install_wsl_scripts(distro: &str) -> Result<()> {
    for (name, body) in [("slot.sh", SLOT_SH), ("provision.sh", PROVISION_SH)] {
        let (rc, o) = wsl(distro, "root", &["bash", "-c", &format!("mkdir -p /opt/autorunners && cat > /opt/autorunners/{name}.new && chmod 755 /opt/autorunners/{name}.new && mv /opt/autorunners/{name}.new /opt/autorunners/{name}")], Some(body), 60).await?;
        if rc != 0 {
            bail!("installing {name} into {distro}: {o}");
        }
    }
    Ok(())
}

fn parse_checks(out: &str) -> Vec<CheckResult> {
    out.lines()
        .filter_map(|l| {
            let mut p = l.splitn(3, '\t');
            match (p.next(), p.next(), p.next()) {
                (Some(s @ ("ok" | "fail" | "warn")), Some(n), Some(d)) => Some(CheckResult {
                    status: s.into(),
                    name: n.into(),
                    detail: d.into(),
                }),
                _ => None,
            }
        })
        .collect()
}

// ---------------------------------------------------------------- Windows helpers
pub fn which_like_runner(name: &str, path: &str) -> Option<PathBuf> {
    // actions/runner WhichUtil: first PATH entry that has name + one of PATHEXT.
    let exts: Vec<String> = std::env::var("PATHEXT")
        .unwrap_or(".COM;.EXE;.BAT;.CMD".into())
        .split(';')
        .map(|s| s.to_string())
        .collect();
    for d in path.split(';').filter(|d| !d.is_empty()) {
        for x in &exts {
            let p = Path::new(d.trim_matches('"')).join(format!("{name}{x}"));
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}
async fn run_cmd(
    prog: &str,
    args: &[&str],
    env: &BTreeMap<String, String>,
    cwd: &str,
    timeout: u64,
) -> (i32, String) {
    let mut c = Command::new(prog);
    c.args(args)
        .envs(env)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    hidden(&mut c);
    match c.spawn() {
        Err(e) => (-1, format!("cannot start {prog}: {e}")),
        Ok(ch) => {
            match tokio::time::timeout(Duration::from_secs(timeout), ch.wait_with_output()).await {
                Err(_) => (-2, format!("{prog} timed out after {timeout}s")),
                Ok(Err(e)) => (-1, e.to_string()),
                Ok(Ok(o)) => (
                    o.status.code().unwrap_or(-1),
                    format!(
                        "{}{}",
                        String::from_utf8_lossy(&o.stdout),
                        String::from_utf8_lossy(&o.stderr)
                    )
                    .trim()
                    .to_string(),
                ),
            }
        }
    }
}
/// Runs a program as a job in the slot would find it: looked up on the slot's `PATH` only. Given a bare name,
/// `Command` on Windows goes on to the daemon's own `PATH`, so a program the slot does not have would answer.
async fn run_slot_cmd(
    prog: &str,
    args: &[&str],
    env: &BTreeMap<String, String>,
    cwd: &str,
    timeout: u64,
) -> (i32, String) {
    match which_like_runner(prog, env.get("PATH").map_or("", String::as_str)) {
        Some(p) => run_cmd(&p.display().to_string(), args, env, cwd, timeout).await,
        None => (-1, format!("no {prog} on the slot PATH")),
    }
}
pub fn rm_rf(p: &Path) -> Result<()> {
    if !p.exists() {
        return Ok(());
    }
    if std::fs::remove_dir_all(p).is_ok() {
        return Ok(());
    }
    // git leaves read-only files; clear the attribute and retry with rmdir.
    let ps = p.display().to_string();
    let _ = std::process::Command::new("cmd")
        .args([
            "/C",
            &format!("attrib -R /S /D \"{ps}\\*\" >NUL 2>&1 & rmdir /S /Q \"{ps}\""),
        ])
        .status();
    if p.exists() {
        bail!("could not delete {ps}");
    }
    Ok(())
}

/// Download URL of the rustup primer (rustup-init) for a platform.
fn rustup_init_url(platform: Platform) -> &'static str {
    match platform {
        Platform::Windows => {
            "https://static.rust-lang.org/rustup/dist/x86_64-pc-windows-msvc/rustup-init.exe"
        }
        Platform::Wsl => {
            "https://static.rust-lang.org/rustup/dist/x86_64-unknown-linux-gnu/rustup-init"
        }
    }
}

/// Where the rustup primer lives in the shared Windows cargo bin ({base} is the pool root's parent).
fn windows_primer_path(base: &str) -> String {
    format!(r"{base}\rust\cargo\bin\rustup.exe")
}

/// Where the rustup primer lives in a WSL slot user's home.
fn wsl_primer_path(user: &str) -> String {
    format!("/home/{user}/.cargo/bin/rustup")
}

/// bash script (run as the slot user in the distro) restoring the primer only when it is missing/broken.
/// It runs the primer, which that user's jobs can replace, so it refuses to run as root.
fn wsl_heal_script(user: &str) -> String {
    let p = wsl_primer_path(user);
    format!(
        "[ \"$(id -u)\" != 0 ] || {{ echo 'the primer self-heal must not run as root'; exit 77; }}\nP={p}\nif ! \"$P\" --version >/dev/null 2>&1; then\n  mkdir -p \"$(dirname \"$P\")\"\n  curl --proto '=https' --tlsv1.2 -sSf {} -o \"$P.tmp.$$\"\n  chmod +x \"$P.tmp.$$\" && mv \"$P.tmp.$$\" \"$P\"\nfi\n\"$P\" --version >/dev/null\n",
        rustup_init_url(Platform::Wsl)
    )
}

// ---------------------------------------------------------------- per-slot rustup home
/// The parts of the shared rustup home a slot's own home links to: nothing is downloaded or stored twice.
const SHARED_RUSTUP_DIRS: [&str; 2] = ["toolchains", "update-hashes"];

/// The shared `settings.toml` as each job starts with it: default toolchain `stable` (what `provision` sets),
/// no directory overrides. `slot.sh rustup-home` does the same for WSL slots.
fn slot_rustup_settings(shared: &str) -> String {
    let mut out = String::from("default_toolchain = \"stable\"\n");
    let mut overrides = false;
    for l in shared.lines() {
        if l.starts_with('[') {
            overrides = l.trim_end() == "[overrides]";
        }
        if !overrides && !l.starts_with("default_toolchain") {
            out.push_str(l);
            out.push('\n');
        }
    }
    out
}

/// A directory junction (`mklink /J`), which unlike a symlink needs no privilege.
#[cfg(windows)]
fn link_dir(target: &Path, link: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    let o = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output()?;
    if !o.status.success() {
        bail!(
            "linking {} to {}: {}",
            link.display(),
            target.display(),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(())
}
#[cfg(not(windows))]
fn link_dir(target: &Path, link: &Path) -> Result<()> {
    Ok(std::os::unix::fs::symlink(target, link)?)
}

/// Removes a link to a directory, never what it points at.
fn unlink_dir(link: &Path) -> std::io::Result<()> {
    if cfg!(windows) {
        std::fs::remove_dir(link)
    } else {
        std::fs::remove_file(link)
    }
}

/// Set up (or reset, before a job) a slot's own rustup home over the shared one.
fn seed_rustup_home(shared: &Path, home: &Path) -> Result<()> {
    std::fs::create_dir_all(home)?;
    // Left behind by a job that was stopped in the middle of an install.
    for d in ["downloads", "tmp"] {
        rm_rf(&home.join(d))?;
    }
    for d in SHARED_RUSTUP_DIRS {
        let (target, link) = (shared.join(d), home.join(d));
        std::fs::create_dir_all(&target)?;
        match std::fs::symlink_metadata(&link) {
            Ok(m) if m.file_type().is_symlink() => {
                if std::fs::canonicalize(&link).ok() == std::fs::canonicalize(&target).ok() {
                    continue;
                }
                unlink_dir(&link)?;
            }
            // A real directory where the link belongs is something a job made in its private home.
            Ok(_) => rm_rf(&link)?,
            Err(_) => {}
        }
        link_dir(&target, &link)?;
    }
    let settings = home.join("settings.toml");
    match std::fs::read_to_string(shared.join("settings.toml")) {
        Ok(s) => std::fs::write(&settings, slot_rustup_settings(&s))?,
        // Not provisioned yet: the health check reports it.
        Err(_) => {
            let _ = std::fs::remove_file(&settings);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- per-slot cargo home (Windows)
/// rustup's proxies: the programs in cargo's `bin` that are rustup under another name.
const RUSTUP_PROXIES: [&str; 13] = [
    "cargo",
    "cargo-clippy",
    "cargo-fmt",
    "cargo-miri",
    "clippy-driver",
    "rls",
    "rust-analyzer",
    "rust-gdb",
    "rust-gdbgui",
    "rust-lldb",
    "rustc",
    "rustdoc",
    "rustfmt",
];

/// Removes what is at `p`: a file, a folder or a link, never what a link points at.
fn remove_entry(p: &Path) -> Result<()> {
    let Ok(m) = std::fs::symlink_metadata(p) else {
        return Ok(());
    };
    if m.file_type().is_symlink() {
        std::fs::remove_dir(p).or_else(|_| std::fs::remove_file(p))?;
    } else if m.is_dir() {
        rm_rf(p)?;
    } else {
        std::fs::remove_file(p)?;
    }
    Ok(())
}

/// Set up (or reset, before a job) a Windows slot's own cargo home from the shared one, as `slot.sh cargo-home`
/// does in WSL: `bin`, cargo's record of what is installed there and the config become the shared home's, and any
/// credentials are removed. `registry` and `git` stay.
///
/// The proxies are hard links to the slot's copy of rustup, because the daemon is not elevated and a symlink needs
/// a privilege or Developer Mode. rust-cache deletes them, as plain files, after a job; this puts them back.
fn seed_cargo_home(shared: &Path, home: &Path) -> Result<()> {
    // A job's link: resetting through it would reset what it points at.
    if std::fs::symlink_metadata(home).is_ok_and(|m| m.file_type().is_symlink()) {
        remove_entry(home)?;
    }
    std::fs::create_dir_all(home)?;
    if std::fs::canonicalize(home).ok() == std::fs::canonicalize(shared).ok() {
        bail!("{} is the shared cargo home", home.display());
    }
    const RECORDS: [&str; 4] = [".crates.toml", ".crates2.json", "config", "config.toml"];
    for x in ["bin", "credentials", "credentials.toml"]
        .iter()
        .chain(&RECORDS)
    {
        remove_entry(&home.join(x)).with_context(|| format!("clearing {x}"))?;
    }
    let bin = home.join("bin");
    std::fs::create_dir(&bin)?;
    // Not provisioned yet: `bin` stays empty and the health check reports it.
    if let Ok(entries) = std::fs::read_dir(shared.join("bin")) {
        for entry in entries {
            let from = entry?.path();
            let proxy = RUSTUP_PROXIES
                .iter()
                .any(|p| from.file_name() == Some(format!("{p}.exe").as_ref()));
            if from.is_file() && !proxy {
                std::fs::copy(&from, bin.join(from.file_name().unwrap()))
                    .with_context(|| format!("copying {}", from.display()))?;
            }
        }
    }
    let rustup = bin.join("rustup.exe");
    if rustup.is_file() {
        for p in RUSTUP_PROXIES {
            std::fs::hard_link(&rustup, bin.join(format!("{p}.exe")))
                .with_context(|| format!("linking {p} to {}", rustup.display()))?;
        }
    }
    for f in RECORDS {
        if shared.join(f).is_file() {
            std::fs::copy(shared.join(f), home.join(f)).with_context(|| format!("copying {f}"))?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- prepare
pub async fn prepare(ctx: &SlotCtx, gh: &crate::github::Gh) -> Result<()> {
    match ctx.pool.platform {
        Platform::Wsl => {
            let pkg = if ctx.devplat.is_some() {
                "-".to_string()
            } else {
                format!(
                    "{}/pkg/actions-runner-linux-x64-{}.tar.gz",
                    ctx.base(),
                    ctx.runner_version
                )
            };
            // Self-heal a missing/broken rustup primer (deleted under us once by job-time tooling;
            // the shims in ~/.cargo/bin dangle without it and every slot then fails health).
            // Before `prepare`, which copies the shared `bin` into the slot's cargo home.
            let script = wsl_heal_script(ctx.user());
            let (rc, o) = wsl(
                ctx.distro(),
                ctx.user(),
                &["bash", "-c", &script],
                None,
                180,
            )
            .await?;
            if rc != 0 {
                bail!("rustup primer self-heal failed: {o}");
            }
            let (rc, o) = wsl(
                ctx.distro(),
                "root",
                &[
                    "/opt/autorunners/slot.sh",
                    "prepare",
                    ctx.user(),
                    &ctx.dir(),
                    &pkg,
                    ctx.slot_rustup_home().as_deref().unwrap_or("-"),
                    ctx.slot_cargo_home().as_deref().unwrap_or("-"),
                ],
                Some(&ctx.env_file()),
                300,
            )
            .await?;
            if rc != 0 {
                bail!("prepare failed: {o}");
            }
            Ok(())
        }
        Platform::Windows => {
            let d = PathBuf::from(ctx.dir());
            std::fs::create_dir_all(&d)?;
            if ctx.devplat.is_none() && !d.join(r"bin\Runner.Listener.exe").exists() {
                let pkg = ctx.win_pkg();
                if !pkg.exists() {
                    std::fs::create_dir_all(pkg.parent().unwrap())?;
                    gh.raw(
                        &[
                            "release".into(),
                            "download".into(),
                            format!("v{}", ctx.runner_version),
                            "-R".into(),
                            "actions/runner".into(),
                            "-p".into(),
                            pkg.file_name().unwrap().to_string_lossy().to_string(),
                            "-D".into(),
                            pkg.parent().unwrap().display().to_string(),
                            "--clobber".into(),
                        ],
                        600,
                    )
                    .await?;
                }
                let (rc, o) = run_cmd(
                    "tar",
                    &[
                        "-xf",
                        &pkg.display().to_string(),
                        "-C",
                        &d.display().to_string(),
                    ],
                    &BTreeMap::new(),
                    &d.display().to_string(),
                    600,
                )
                .await;
                if rc != 0 {
                    bail!("extracting runner: {o}");
                }
            }
            // Ephemeral slot: nothing from the previous job survives.
            for x in ["_work", "_tmp"] {
                rm_rf(&d.join(x))?;
            }
            for f in [
                ".runner",
                ".credentials",
                ".credentials_rsaparams",
                ".runner_migrated",
                ".credentials_migrated",
            ] {
                let _ = std::fs::remove_file(d.join(f));
            }
            for x in ["_work", "_tmp", "toolcache"] {
                std::fs::create_dir_all(d.join(x))?;
            }
            if let Some(sd) = ctx.env().get("SCCACHE_DIR") {
                std::fs::create_dir_all(sd)?;
            }
            // Self-heal a missing/broken rustup primer (see the WSL note): the slot's cargo home is built from the
            // one in {base}\rust\cargo\bin, and without it health fails at `rustc +toolchain` / `cargo run`.
            {
                let primer = windows_primer_path(&ctx.base());
                let env = ctx.env();
                let cwd = d.display().to_string();
                // Probe the primer by absolute path, not by name: a stray `rustup` elsewhere on PATH
                // would report healthy while the shared primer is missing.
                let (rc, _) = run_cmd(&primer, &["--version"], &env, &cwd, 30).await;
                if rc != 0 {
                    if let Some(parent) = Path::new(&primer).parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    let resp = reqwest::get(rustup_init_url(Platform::Windows))
                        .await
                        .context("downloading rustup primer")?;
                    let resp = resp
                        .error_for_status()
                        .context("downloading rustup primer")?;
                    let bytes = resp.bytes().await.context("reading rustup primer body")?;
                    let tmp = format!("{primer}.tmp{}", std::process::id());
                    std::fs::write(&tmp, &bytes).context("installing rustup primer")?;
                    std::fs::rename(&tmp, &primer).context("installing rustup primer")?;
                    let (rc2, o2) = run_cmd(&primer, &["--version"], &env, &cwd, 30).await;
                    if rc2 != 0 {
                        bail!("rustup primer restored but still not runnable: {o2}");
                    }
                }
            }
            if let Some(home) = ctx.slot_rustup_home() {
                seed_rustup_home(Path::new(&ctx.shared_rustup_home()), Path::new(&home))
                    .context("setting up the slot's rustup home")?;
            }
            // After the primer self-heal: this copies the shared `bin`.
            if let Some(home) = ctx.slot_cargo_home() {
                seed_cargo_home(Path::new(&ctx.shared_cargo_home()), Path::new(&home))
                    .context("setting up the slot's cargo home")?;
            }
            std::fs::write(d.join(".env"), ctx.env_file())?;
            std::fs::write(
                d.join(".path"),
                ctx.env().get("PATH").cloned().unwrap_or_default(),
            )?;
            Ok(())
        }
    }
}

// ---------------------------------------------------------------- health
pub async fn health(ctx: &SlotCtx, full: bool) -> HealthReport {
    let t0 = Instant::now();
    let checks = match ctx.pool.platform {
        Platform::Wsl => {
            let args = [
                "/opt/autorunners/slot.sh",
                "health",
                ctx.user(),
                &ctx.dir(),
                &ctx.threads().to_string(),
                if full { "1" } else { "0" },
                if ctx.pool.sccache { "1" } else { "0" },
                &ctx.min_free_gb.to_string(),
            ];
            match wsl(
                ctx.distro(),
                "root",
                &args,
                Some(&ctx.env_file()),
                if full { 420 } else { 120 },
            )
            .await
            {
                Ok((_, o)) => {
                    let c = parse_checks(&o);
                    if c.is_empty() {
                        vec![CheckResult {
                            status: "fail".into(),
                            name: "health-script".into(),
                            detail: o.chars().take(400).collect(),
                        }]
                    } else {
                        c
                    }
                }
                Err(e) => vec![CheckResult {
                    status: "fail".into(),
                    name: "wsl".into(),
                    detail: e.to_string(),
                }],
            }
        }
        Platform::Windows => win_health(ctx, full).await,
    };
    let mut checks = checks;
    if ctx.pool.platform == Platform::Wsl {
        checks.push(wsl_host_disk(ctx).await);
        if let Some(dp) = &ctx.devplat {
            checks.extend(wsl_devplat_checks(ctx, dp).await);
        }
    }
    if full && ctx.pool.sccache && ctx.pool.platform == Platform::Windows {
        // The probe build started a cache server outside the slot's job; stop it so the slot's own one (inside the job) takes over.
        let env = ctx.env();
        let _ = run_cmd(
            env.get("RUSTC_WRAPPER").unwrap(),
            &["--stop-server"],
            &env,
            &ctx.dir(),
            30,
        )
        .await;
    }
    let passed = checks.iter().all(|c| c.status != "fail");
    HealthReport {
        at: Utc::now(),
        full,
        passed,
        checks,
        duration_ms: t0.elapsed().as_millis() as u64,
    }
}

/// A DevPlat WSL slot needs the `devplat` executable and a readable credential file inside the distro.
async fn wsl_devplat_checks(ctx: &SlotCtx, dp: &DevplatCtx) -> Vec<CheckResult> {
    let mut out = vec![];
    let cred = wsl_path(&dp.credential_file);
    for (name, flag, path, hint) in [
        ("devplat", "-x", dp.exe.as_str(), "host.devplat_wsl"),
        ("devplat-credential", "-s", cred.as_str(), "credential_file"),
    ] {
        let ok = matches!(
            wsl(ctx.distro(), "root", &["test", flag, path], None, 30).await,
            Ok((0, _))
        );
        out.push(CheckResult {
            status: if ok { "ok" } else { "fail" }.into(),
            name: name.into(),
            detail: if ok {
                "usable".into()
            } else {
                format!("{path} missing, empty or not executable ({hint})")
            },
        });
    }
    out
}

/// The distro's ext4.vhdx grows on the Windows drive that holds it, so a WSL slot is only healthy
/// while that host drive has room too (the free space df reports inside the VM is virtual).
async fn wsl_host_disk(ctx: &SlotCtx) -> CheckResult {
    let ps = format!(
        r#"$d=Get-ChildItem HKCU:\Software\Microsoft\Windows\CurrentVersion\Lxss | % {{ Get-ItemProperty $_.PSPath }} | ? DistributionName -eq '{}' | select -First 1; if(-not $d){{'none'}} else {{ $b=$d.BasePath.Replace('\\?\',''); "$([math]::Floor((Get-PSDrive $b.Substring(0,1)).Free/1GB))`t$b" }}"#,
        ctx.distro()
    );
    let env = BTreeMap::new();
    let (_, o) = run_cmd("pwsh", &["-NoProfile", "-Command", &ps], &env, r"C:\", 60).await;
    let o = o.trim().to_string();
    let mut it = o.splitn(2, '\t');
    let (g, base) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
    match g.parse::<u64>() {
        Ok(g) if g >= ctx.min_free_gb => CheckResult {
            status: "ok".into(),
            name: "host-disk".into(),
            detail: format!("{g}G free on the drive holding {base}"),
        },
        Ok(g) => CheckResult {
            status: "fail".into(),
            name: "host-disk".into(),
            detail: format!(
                "{g}G free < {}G on the drive holding {base} (the distro's vhdx grows there)",
                ctx.min_free_gb
            ),
        },
        Err(_) => CheckResult {
            status: "warn".into(),
            name: "host-disk".into(),
            detail: format!("could not read host free space: {o}"),
        },
    }
}

async fn win_health(ctx: &SlotCtx, full: bool) -> Vec<CheckResult> {
    let mut v = vec![];
    let mut r = |s: &str, n: &str, d: String| {
        v.push(CheckResult {
            status: s.into(),
            name: n.into(),
            detail: d,
        })
    };
    let env = ctx.env();
    let path = env.get("PATH").cloned().unwrap_or_default();
    let d = ctx.dir();
    if let Some(dp) = &ctx.devplat {
        if Path::new(&dp.exe).is_file() {
            r("ok", "devplat", dp.exe.clone())
        } else {
            r(
                "fail",
                "devplat",
                format!("{} missing (host.devplat_windows)", dp.exe),
            )
        }
        // Only whether the file is usable is reported, never what is in it.
        match std::fs::read_to_string(&dp.credential_file) {
            Ok(c) if !c.trim().is_empty() => r(
                "ok",
                "devplat-credential",
                "credential file readable".into(),
            ),
            _ => r(
                "fail",
                "devplat-credential",
                format!("{} missing or empty", dp.credential_file),
            ),
        }
    } else {
        let listener = Path::new(&d).join(r"bin\Runner.Listener.exe");
        if listener.exists() {
            r("ok", "runner", listener.display().to_string())
        } else {
            r("fail", "runner", format!("{} missing", listener.display()))
        }
    }
    // 1. The bash the runner will pick for `shell: bash` (tonight's failure: it picked WSL's System32\bash.exe).
    match which_like_runner("bash", &path) {
        Some(b) => {
            let bl = b.display().to_string().to_lowercase();
            if bl.contains(r"\git\") && !bl.contains("system32") {
                let temp = Path::new(&d).join(r"_work\_temp");
                let _ = std::fs::create_dir_all(&temp);
                let script = temp.join("ar-health.sh");
                let _ = std::fs::write(&script, "echo \"ar-bash-ok:$BASH_VERSION:$(pwd)\"\n");
                let (rc, o) = run_cmd(
                    &b.display().to_string(),
                    &[
                        "--noprofile",
                        "--norc",
                        "-e",
                        "-o",
                        "pipefail",
                        &script.display().to_string(),
                    ],
                    &env,
                    &Path::new(&d).join("_work").display().to_string(),
                    60,
                )
                .await;
                let _ = std::fs::remove_file(&script);
                if rc == 0 && o.starts_with("ar-bash-ok:") {
                    r(
                        "ok",
                        "bash",
                        format!("{} ran a script by Windows path: {o}", b.display()),
                    )
                } else {
                    r(
                        "fail",
                        "bash",
                        format!("{} could not run {}: {o}", b.display(), script.display()),
                    )
                }
            } else {
                r(
                    "fail",
                    "bash",
                    format!("runner would use {} (not Git Bash)", b.display()),
                )
            }
        }
        None => r("fail", "bash", "no bash on the slot PATH".into()),
    }
    // 2. work dir + disk
    let w = Path::new(&d).join(r"_work\.ar-w");
    match std::fs::write(&w, b"x").and_then(|_| std::fs::remove_file(&w)) {
        Ok(_) => r("ok", "workdir", format!(r"{d}\_work writable")),
        Err(e) => r("fail", "workdir", e.to_string()),
    }
    let (_, o) = run_slot_cmd(
        "pwsh",
        &[
            "-NoProfile",
            "-Command",
            &format!("[math]::Floor((Get-PSDrive {}).Free/1GB)", &d[..1]),
        ],
        &env,
        &d,
        60,
    )
    .await;
    match o.trim().parse::<u64>() {
        Ok(g) if g >= ctx.min_free_gb => r("ok", "disk", format!("{g}G free")),
        Ok(g) => r("fail", "disk", format!("{g}G free < {}G", ctx.min_free_gb)),
        Err(_) => r("warn", "disk", format!("could not read free space: {o}")),
    }
    // 3. toolchains the TransferDaemon workflows use on Windows
    for t in ["git", "pwsh", "tar", "curl"] {
        match which_like_runner(t, &path) {
            Some(p) => r("ok", &format!("tool:{t}"), p.display().to_string()),
            None => r("fail", &format!("tool:{t}"), "missing".into()),
        }
    }
    let (rc, o) = run_slot_cmd("rustup", &["--version"], &env, &d, 60).await;
    if rc == 0 {
        r("ok", "rustup", o.lines().next().unwrap_or("").into())
    } else {
        r("fail", "rustup", o)
    }
    let (rc, o) = run_slot_cmd(
        "rustc",
        &["+stable-x86_64-pc-windows-msvc", "-V"],
        &env,
        &d,
        60,
    )
    .await;
    if rc == 0 {
        r("ok", "rust:stable-msvc", o)
    } else {
        r("fail", "rust:stable-msvc", o)
    }
    // 4. sccache
    if ctx.pool.sccache {
        let w = env.get("RUSTC_WRAPPER").cloned().unwrap_or_default();
        let (rc, o) = run_cmd(&w, &["--version"], &env, &d, 30).await;
        if rc == 0 {
            r("ok", "sccache-bin", format!("{w}: {o}"))
        } else {
            r("fail", "sccache-bin", format!("{w}: {o}"))
        }
    }
    // 5. full: build and run a probe crate through the exact slot environment (MSVC linker, wrapper, rustup)
    if full {
        let p = Path::new(&d).join(r"_work\_temp\ar-probe");
        let _ = rm_rf(&p);
        let _ = std::fs::create_dir_all(p.join("src"));
        let _ = std::fs::write(
            p.join("Cargo.toml"),
            "[package]\nname=\"ar_probe\"\nversion=\"0.1.0\"\nedition=\"2021\"\n[dependencies]\n",
        );
        let _ = std::fs::write(
            p.join(r"src\main.rs"),
            "fn main(){println!(\"ar-probe-ok\");}\n",
        );
        let mut e2 = env.clone();
        e2.insert("SCCACHE_IGNORE_SERVER_IO_ERROR".into(), "0".into());
        let (rc, o) = run_slot_cmd(
            "cargo",
            &["+stable-x86_64-pc-windows-msvc", "run", "-q"],
            &e2,
            &p.display().to_string(),
            300,
        )
        .await;
        if rc == 0 && o.trim().ends_with("ar-probe-ok") {
            r(
                "ok",
                "cargo-build",
                "probe crate built (MSVC) and ran".into(),
            )
        } else {
            r(
                "fail",
                "cargo-build",
                o.lines().rev().take(4).collect::<Vec<_>>().join(" | "),
            )
        }
        let _ = rm_rf(&p);
    }
    v
}

// ---------------------------------------------------------------- configure (register with GitHub)
pub async fn configure(
    ctx: &SlotCtx,
    reg_name: &str,
    token: &str,
    labels: &[String],
    nodefault: bool,
) -> Result<u64> {
    let l = labels.join(",");
    match ctx.pool.platform {
        Platform::Wsl => {
            let (rc, o) = wsl(
                ctx.distro(),
                "root",
                &[
                    "/opt/autorunners/slot.sh",
                    "config",
                    ctx.user(),
                    &ctx.dir(),
                    &ctx.url(),
                    reg_name,
                    &l,
                    if nodefault { "1" } else { "0" },
                ],
                Some(&format!("{token}\n")),
                180,
            )
            .await?;
            if rc != 0 {
                bail!(
                    "config.sh failed: {}",
                    o.lines().rev().take(5).collect::<Vec<_>>().join(" | ")
                );
            }
            o.lines()
                .find_map(|x| x.strip_prefix("agentId="))
                .and_then(|x| x.trim().parse().ok())
                .ok_or_else(|| anyhow!("no agentId after config: {o}"))
        }
        Platform::Windows => {
            let d = ctx.dir();
            let mut env = ctx.env();
            env.insert("ACTIONS_RUNNER_INPUT_TOKEN".into(), token.into());
            let mut args = vec![
                "configure",
                "--unattended",
                "--ephemeral",
                "--replace",
                "--disableupdate",
                "--url",
                &ctx.pool.repo,
                "--name",
                reg_name,
                "--labels",
                &l,
                "--work",
                "_work",
            ];
            let url = ctx.url();
            args[6] = &url;
            if nodefault {
                args.push("--no-default-labels");
            }
            let (rc, o) = run_cmd(
                &format!(r"{d}\bin\Runner.Listener.exe"),
                &args,
                &env,
                &d,
                180,
            )
            .await;
            if rc != 0 {
                bail!(
                    "runner configure failed: {}",
                    o.lines()
                        .filter(|x| !x.to_lowercase().contains("token"))
                        .rev()
                        .take(5)
                        .collect::<Vec<_>>()
                        .join(" | ")
                );
            }
            let s = std::fs::read_to_string(Path::new(&d).join(".runner"))
                .context(".runner missing after configure")?;
            let s = s.trim_start_matches('\u{feff}');
            let v: serde_json::Value = serde_json::from_str(s)?;
            v["agentId"]
                .as_u64()
                .ok_or_else(|| anyhow!("no agentId in .runner"))
        }
    }
}

// ---------------------------------------------------------------- run
pub struct Running {
    pub child: Child,
    #[cfg(windows)]
    pub job: Option<std::sync::Arc<crate::win::Job>>,
}

/// The CPU argument of `slot.sh run`: a plain list pins with `taskset` for good; `cg:<list>` pins through the
/// scope's cpuset, which `slot.sh cpus` can change while the job runs.
pub fn wsl_pin(ctx: &SlotCtx) -> String {
    let l = cpu_list(&ctx.plan.cpus);
    if ctx.dynamic {
        format!("cg:{l}")
    } else {
        l
    }
}

/// Change the CPUs of a running WSL slot's cgroup scope. Err when the scope cannot be re-pinned.
pub async fn wsl_set_cpus(ctx: &SlotCtx, cpus: &[u32]) -> Result<()> {
    let list = cpu_list(cpus);
    let (rc, out) = wsl(
        ctx.distro(),
        "root",
        &["/opt/autorunners/slot.sh", "cpus", &ctx.unit(), &list],
        None,
        30,
    )
    .await?;
    if rc != 0 {
        bail!("{}", out.trim());
    }
    Ok(())
}

pub async fn spawn(ctx: &SlotCtx) -> Result<Running> {
    match ctx.pool.platform {
        Platform::Wsl => {
            let swap = (ctx.plan.memory_mb / 2).to_string();
            let mut c = Command::new("wsl.exe");
            c.args([
                "-d",
                ctx.distro(),
                "-u",
                "root",
                "--exec",
                "/opt/autorunners/slot.sh",
                "run",
                &ctx.unit(),
                ctx.user(),
                &ctx.dir(),
                &wsl_pin(ctx),
                &ctx.plan.memory_mb.to_string(),
                &swap,
            ])
            .args(
                ctx.devplat_args()
                    .map(|a| {
                        std::iter::once(ctx.devplat.as_ref().unwrap().exe.clone())
                            .chain(a)
                            .collect::<Vec<String>>()
                    })
                    .unwrap_or_default(),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
            hidden(&mut c);
            Ok(Running {
                child: c.spawn()?,
                #[cfg(windows)]
                job: None,
            })
        }
        Platform::Windows => spawn_windows(ctx).await,
    }
}

#[cfg(windows)]
async fn spawn_windows(ctx: &SlotCtx) -> Result<Running> {
    use crate::win::*;
    let job = std::sync::Arc::new(Job::new(
        &format!("Local\\AutoRunners-{}", ctx.plan.name),
        ar_core::config::affinity_mask(&ctx.plan.cpus),
        ctx.plan.memory_mb * 1024 * 1024,
    )?);
    let env = ctx.env();
    let d = ctx.dir();
    let start_in_job = |prog: &str, args: &[&str], cwd: &str, piped: bool| -> Result<Child> {
        let mut c = Command::new(prog);
        c.args(args)
            .envs(&env)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
        if piped {
            c.stdout(Stdio::piped()).stderr(Stdio::piped());
        } else {
            c.stdout(Stdio::null()).stderr(Stdio::null());
        }
        let ch = c.spawn()?;
        let pid = ch.id().ok_or_else(|| anyhow!("no pid"))?;
        if let Err(e) = job.assign_pid(pid) {
            job.terminate();
            return Err(e);
        }
        resume_process(pid)?;
        Ok(ch)
    };
    if ctx.pool.sccache {
        // Start this slot's cache server inside the job (so its compiles obey the slot's CPU/RAM limits), from a directory that is never deleted.
        let w = env.get("RUSTC_WRAPPER").unwrap().clone();
        let sd = env.get("SCCACHE_DIR").unwrap().clone();
        let mut ch = start_in_job(&w, &["--start-server"], &sd, false)?;
        let _ = tokio::time::timeout(Duration::from_secs(60), ch.wait()).await;
    }
    let child = match (&ctx.devplat, ctx.devplat_args()) {
        (Some(dp), Some(args)) => {
            let a: Vec<&str> = args.iter().map(String::as_str).collect();
            start_in_job(&dp.exe, &a, &d, true)?
        }
        _ => start_in_job(&format!(r"{d}\bin\Runner.Listener.exe"), &["run"], &d, true)?,
    };
    Ok(Running {
        child,
        job: Some(job),
    })
}
#[cfg(not(windows))]
async fn spawn_windows(_ctx: &SlotCtx) -> Result<Running> {
    bail!("windows pools need Windows")
}

pub async fn kill(ctx: &SlotCtx, r: &mut Running) {
    #[cfg(windows)]
    if let Some(j) = &r.job {
        j.terminate();
    }
    if ctx.pool.platform == Platform::Wsl {
        let _ = wsl(
            ctx.distro(),
            "root",
            &["/opt/autorunners/slot.sh", "stop", &ctx.unit()],
            None,
            60,
        )
        .await;
    }
    let _ = r.child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(20), r.child.wait()).await;
}

pub async fn provision(ctx: &SlotCtx, gh: &crate::github::Gh) -> Result<String> {
    match ctx.pool.platform {
        Platform::Wsl => {
            install_wsl_scripts(ctx.distro()).await?;
            let (rc, o) = wsl(
                ctx.distro(),
                "root",
                &[
                    "/opt/autorunners/provision.sh",
                    ctx.user(),
                    &ctx.runner_version,
                ],
                None,
                3600,
            )
            .await?;
            if rc != 0 {
                bail!(
                    "provision failed: {}",
                    o.lines().rev().take(8).collect::<Vec<_>>().join(" | ")
                );
            }
            Ok(o.lines().rev().take(5).collect::<Vec<_>>().join("\n"))
        }
        Platform::Windows => {
            let b = ctx.base();
            let mut log = vec![];
            for x in ["bin", "pkg", r"rust\cargo", r"rust\rustup", "sccache"] {
                std::fs::create_dir_all(format!(r"{b}\{x}"))?;
            }
            let env = ctx.provision_env();
            if !Path::new(&format!(r"{b}\rust\cargo\bin\rustup.exe")).exists() {
                let init = format!(r"{b}\pkg\rustup-init.exe");
                if !Path::new(&init).exists() {
                    let (rc, o) = run_cmd("curl.exe", &["-fsSL", "-o", &init, "https://static.rust-lang.org/rustup/dist/x86_64-pc-windows-msvc/rustup-init.exe"], &env, &b, 300).await;
                    if rc != 0 {
                        bail!("download rustup-init: {o}");
                    }
                }
                let (rc, o) = run_cmd(
                    &init,
                    &[
                        "-y",
                        "--no-modify-path",
                        "--default-host",
                        "x86_64-pc-windows-msvc",
                        "--default-toolchain",
                        "stable",
                        "--profile",
                        "minimal",
                        "-c",
                        "rustfmt",
                        "-c",
                        "clippy",
                    ],
                    &env,
                    &b,
                    1800,
                )
                .await;
                if rc != 0 {
                    bail!("rustup-init: {o}");
                }
                log.push("rustup installed".to_string());
            }
            let (rc, o) = run_cmd(
                &format!(r"{b}\rust\cargo\bin\rustup.exe"),
                &[
                    "toolchain",
                    "install",
                    "stable-x86_64-pc-windows-msvc",
                    "--profile",
                    "minimal",
                    "-c",
                    "rustfmt",
                    "-c",
                    "clippy",
                    "--no-self-update",
                ],
                &env,
                &b,
                1800,
            )
            .await;
            if rc != 0 {
                bail!("rustup toolchain install: {o}");
            }
            log.push("stable-msvc toolchain ok".into());
            if ctx.pool.sccache && !Path::new(&format!(r"{b}\bin\sccache.exe")).exists() {
                let v = "0.21.0";
                let f = format!("sccache-v{v}-x86_64-pc-windows-msvc.zip");
                gh.raw(
                    &[
                        "release".into(),
                        "download".into(),
                        format!("v{v}"),
                        "-R".into(),
                        "mozilla/sccache".into(),
                        "-p".into(),
                        f.clone(),
                        "-p".into(),
                        format!("{f}.sha256"),
                        "-D".into(),
                        format!(r"{b}\pkg"),
                        "--clobber".into(),
                    ],
                    300,
                )
                .await?;
                let (rc, o) = run_cmd("pwsh", &["-NoProfile", "-Command", &format!(r"$h=(Get-FileHash '{b}\pkg\{f}' -Algorithm SHA256).Hash.ToLower(); $e=(Get-Content '{b}\pkg\{f}.sha256' -Raw).Trim().Substring(0,64).ToLower(); if($h -ne $e){{throw 'checksum mismatch'}}; Expand-Archive -Force '{b}\pkg\{f}' '{b}\pkg\sccache-x'; Copy-Item (Get-ChildItem '{b}\pkg\sccache-x' -Recurse -Filter sccache.exe | Select -First 1).FullName '{b}\bin\sccache.exe' -Force; 'ok'")], &env, &b, 300).await;
                if rc != 0 {
                    bail!("sccache install: {o}");
                }
                log.push(format!("sccache {v} installed (sha256 verified)"));
            }
            Ok(log.join("\n"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rustup_init_urls_are_the_official_static_dist() {
        assert_eq!(
            rustup_init_url(Platform::Windows),
            "https://static.rust-lang.org/rustup/dist/x86_64-pc-windows-msvc/rustup-init.exe"
        );
        assert_eq!(
            rustup_init_url(Platform::Wsl),
            "https://static.rust-lang.org/rustup/dist/x86_64-unknown-linux-gnu/rustup-init"
        );
    }

    #[test]
    fn primer_paths_match_slot_layouts() {
        assert_eq!(
            windows_primer_path(r"C:\ar"),
            r"C:\ar\rust\cargo\bin\rustup.exe"
        );
        assert_eq!(
            wsl_primer_path("gh-runner"),
            "/home/gh-runner/.cargo/bin/rustup"
        );
    }

    #[test]
    fn wsl_heal_script_restores_only_a_broken_primer() {
        let s = wsl_heal_script("gh-runner");
        assert!(s.contains("P=/home/gh-runner/.cargo/bin/rustup"), "{s}");
        assert!(s.contains(rustup_init_url(Platform::Wsl)), "{s}");
        assert!(!s.contains("chown"), "{s}");
        assert!(s.contains(".tmp.$$"), "{s}");
        assert!(s.contains("if ! \"$P\" --version"), "{s}");
    }
}

/// Jobs run `rustup default <toolchain>` (dtolnay/rust-toolchain does), which writes into the rustup home.
/// A home shared by the slots lets one job change another's toolchain mid-run.
#[cfg(test)]
mod rustup_home_tests {
    use super::devplat_tests::ctx;
    use super::*;

    const SHARED_SETTINGS: &str = concat!(
        "version = \"12\"\n",
        "default_toolchain = \"nightly-x86_64-unknown-linux-gnu\"\n",
        "profile = \"minimal\"\n",
        "\n",
        "[overrides]\n",
        "\"/home/gh-runner/ar/p/1/_work/x/x\" = \"stable-x86_64-unknown-linux-gnu\"\n",
    );

    pub(super) fn slot(platform: Platform, n: u32) -> SlotCtx {
        let mut c = ctx(platform, &[]);
        c.devplat = None;
        c.pool.env.clear();
        c.pool.root = match platform {
            Platform::Windows => r"C:\ar\p".into(),
            Platform::Wsl => "/home/gh-runner/ar/p".into(),
        };
        c.plan.n = n;
        c.plan.name = format!("ar-h-p-{n}");
        c
    }

    #[test]
    fn each_slot_has_a_rustup_home_of_its_own() {
        for (platform, shared) in [
            (Platform::Windows, r"C:\ar\rust\rustup"),
            (Platform::Wsl, "/home/gh-runner/.rustup"),
        ] {
            let home = |n| slot(platform, n).env().get("RUSTUP_HOME").cloned();
            let (a, b) = (home(1), home(2));
            assert!(a.is_some(), "{platform:?}: no RUSTUP_HOME");
            assert_ne!(a, b, "{platform:?}: two slots share one rustup home");
            assert_ne!(a.as_deref(), Some(shared), "{platform:?}");
            assert_ne!(b.as_deref(), Some(shared), "{platform:?}");
        }
    }

    #[test]
    fn a_pool_that_sets_rustup_home_keeps_it() {
        let mut c = slot(Platform::Wsl, 1);
        c.pool
            .env
            .insert("RUSTUP_HOME".into(), "/opt/rustup".into());
        assert_eq!(c.env()["RUSTUP_HOME"], "/opt/rustup");
    }

    /// A shared home as a past job left it: nightly as default, an override, one installed toolchain.
    fn shared_home(root: &Path) -> PathBuf {
        let shared = root.join("shared");
        std::fs::create_dir_all(shared.join("toolchains").join("stable-x")).unwrap();
        std::fs::write(shared.join("toolchains/stable-x/marker"), "tc").unwrap();
        std::fs::write(shared.join("settings.toml"), SHARED_SETTINGS).unwrap();
        shared
    }

    fn assert_fresh_slot_home(home: &Path) {
        let s = std::fs::read_to_string(home.join("settings.toml")).unwrap();
        assert!(s.contains("default_toolchain = \"stable\"\n"), "{s}");
        assert!(s.contains("version = \"12\""), "{s}");
        assert!(s.contains("profile = \"minimal\""), "{s}");
        assert!(!s.contains("nightly") && !s.contains("overrides"), "{s}");
        // The toolchains are the shared ones, not a copy.
        let link = home.join("toolchains");
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "{} is not a link",
            link.display()
        );
        assert_eq!(
            std::fs::read_to_string(link.join("stable-x/marker")).unwrap(),
            "tc"
        );
    }

    #[test]
    fn a_seeded_home_is_private_and_reset_before_each_job() {
        // A space in the path: junctions are made through `cmd`.
        let t = tempfile::Builder::new()
            .prefix("ar rustup ")
            .tempdir()
            .unwrap();
        let shared = shared_home(t.path());
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        seed_rustup_home(&shared, &a).unwrap();
        seed_rustup_home(&shared, &b).unwrap();
        assert_fresh_slot_home(&a);
        assert_fresh_slot_home(&b);
        // A job in slot a runs `rustup default nightly`: nobody else sees it, and slot a's next job does not either.
        std::fs::write(a.join("settings.toml"), "default_toolchain = \"nightly\"\n").unwrap();
        std::fs::create_dir_all(a.join("downloads")).unwrap();
        std::fs::write(a.join("downloads/x.partial"), "x").unwrap();
        assert_fresh_slot_home(&b);
        assert_eq!(
            std::fs::read_to_string(shared.join("settings.toml")).unwrap(),
            SHARED_SETTINGS
        );
        seed_rustup_home(&shared, &a).unwrap();
        assert_fresh_slot_home(&a);
        assert!(!a.join("downloads").exists());
    }

    #[test]
    fn seeding_replaces_what_a_job_put_where_the_links_belong() {
        let t = tempfile::tempdir().unwrap();
        let shared = shared_home(t.path());
        let home = t.path().join("a");
        // A real directory, and a link to somewhere else.
        std::fs::create_dir_all(home.join("toolchains/own")).unwrap();
        let other = t.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("keep"), "k").unwrap();
        link_dir(&other, &home.join("update-hashes")).unwrap();
        seed_rustup_home(&shared, &home).unwrap();
        assert_fresh_slot_home(&home);
        assert!(!shared.join("toolchains/own").exists());
        std::fs::write(home.join("update-hashes/h"), "h").unwrap();
        assert!(shared.join("update-hashes/h").is_file());
        assert!(
            other.join("keep").is_file(),
            "the old link's target was deleted"
        );
    }

    /// Git Bash on Windows (System32's `bash` is WSL's), plain `bash` elsewhere.
    pub(super) fn bash() -> Option<&'static str> {
        if cfg!(windows) {
            let p = r"C:\Program Files\Git\bin\bash.exe";
            Path::new(p).is_file().then_some(p)
        } else {
            Some("bash")
        }
    }

    pub(super) fn run_bash(bash: &str, args: &[&str], script: &str) -> (i32, String) {
        use std::io::Write;
        let mut c = std::process::Command::new(bash);
        c.args(["-s", "--"])
            .args(args)
            .env("MSYS", "winsymlinks:nativestrict")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut ch = c.spawn().unwrap();
        let script = script.replace('\r', "");
        ch.stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let o = ch.wait_with_output().unwrap();
        (
            o.status.code().unwrap_or(-1),
            format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
        )
    }

    #[test]
    fn slot_sh_gives_a_slot_its_own_settings_over_the_shared_toolchains() {
        let Some(bash) = bash() else {
            eprintln!("skipped: no bash");
            return;
        };
        let t = tempfile::tempdir().unwrap();
        let sh = |p: &Path| p.display().to_string().replace('\\', "/");
        let probe = format!("cd '{}' && mkdir d && ln -s \"$PWD/d\" l", sh(t.path()));
        if run_bash(bash, &[], &probe).0 != 0 {
            eprintln!("skipped: this account cannot create symlinks");
            return;
        }
        let shared = shared_home(t.path());
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        let seed = |home: &Path| {
            let (rc, o) = run_bash(bash, &["rustup-home", &sh(&shared), &sh(home)], SLOT_SH);
            assert_eq!(rc, 0, "{o}");
        };
        seed(&a);
        seed(&b);
        assert_fresh_slot_home(&a);
        assert_fresh_slot_home(&b);
        // A job in slot a runs `rustup default nightly`: nobody else sees it, and slot a's next job does not either.
        std::fs::write(a.join("settings.toml"), "default_toolchain = \"nightly\"\n").unwrap();
        assert_fresh_slot_home(&b);
        assert_eq!(
            std::fs::read_to_string(shared.join("settings.toml")).unwrap(),
            SHARED_SETTINGS
        );
        seed(&a);
        assert_fresh_slot_home(&a);
    }
}

/// `Swatinem/rust-cache`'s post step deletes crate sources and the files that were in `bin` before the job. In a cargo
/// home the Linux slots share, one job deletes what another is building with.
#[cfg(test)]
mod cargo_home_tests {
    use super::rustup_home_tests::{bash, run_bash, slot};
    use super::*;

    #[test]
    fn each_wsl_slot_has_a_cargo_home_of_its_own() {
        let home = |n| slot(Platform::Wsl, n).env().get("CARGO_HOME").cloned();
        let (a, b) = (home(1), home(2));
        assert!(a.is_some(), "no CARGO_HOME");
        assert_ne!(a, b, "two slots share one cargo home");
        assert_ne!(a.as_deref(), Some("/home/gh-runner/.cargo"));
        // Its `bin` is the one on PATH, and the shared one is not.
        let path = slot(Platform::Wsl, 1).env()["PATH"].clone();
        assert!(path.starts_with(&format!("{}/bin:", a.unwrap())), "{path}");
        assert!(!path.contains("/home/gh-runner/.cargo"), "{path}");
    }

    #[test]
    fn each_windows_slot_has_a_cargo_home_of_its_own() {
        let env = |n| slot(Platform::Windows, n).env();
        let (a, b) = (env(1), env(2));
        let home = &a["CARGO_HOME"];
        assert_ne!(home, &b["CARGO_HOME"], "two slots share one cargo home");
        assert_ne!(home, r"C:\ar\rust\cargo");
        // Its `bin` is the one on PATH, and the shared one is not.
        let path = &a["PATH"];
        assert!(path.contains(&format!(r";{home}\bin;")), "{path}");
        assert!(!path.contains(r"C:\ar\rust\cargo\bin"), "{path}");
    }

    #[test]
    fn a_pool_that_sets_cargo_home_keeps_it() {
        for platform in [Platform::Windows, Platform::Wsl] {
            let mut c = slot(platform, 1);
            c.pool.env.insert("CARGO_HOME".into(), "/opt/cargo".into());
            assert_eq!(c.env()["CARGO_HOME"], "/opt/cargo");
            assert_eq!(c.slot_cargo_home(), None);
        }
    }

    #[test]
    fn provision_installs_into_the_shared_windows_homes() {
        let env = slot(Platform::Windows, 1).provision_env();
        assert_eq!(env["CARGO_HOME"], r"C:\ar\rust\cargo");
        assert_eq!(env["RUSTUP_HOME"], r"C:\ar\rust\rustup");
        let path = &env["PATH"];
        assert!(path.contains(r";C:\ar\rust\cargo\bin;"), "{path}");
        assert!(!path.contains("cargo-slots"), "{path}");
    }

    /// A shared Windows home as `provision` leaves it. Its `cargo.exe` stands for a proxy of any kind.
    fn windows_shared(root: &Path) -> PathBuf {
        let shared = root.join("shared");
        std::fs::create_dir_all(shared.join("bin")).unwrap();
        for (file, body) in [
            ("bin/rustup.exe", "rustup"),
            ("bin/cargo.exe", "shared proxy"),
            ("bin/cargo-audit.exe", "audit"),
            (".crates.toml", "tracked"),
            ("config.toml", "[net]\n"),
        ] {
            std::fs::write(shared.join(file), body).unwrap();
        }
        shared
    }

    fn read(p: PathBuf) -> Option<String> {
        std::fs::read_to_string(p).ok()
    }

    fn is_link(p: &Path) -> bool {
        std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink())
    }

    #[test]
    fn a_windows_job_can_clean_its_cargo_home_without_harming_anyone_else() {
        use std::io::Write;
        let t = tempfile::tempdir().unwrap();
        let shared = windows_shared(t.path());
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        seed_cargo_home(&shared, &a).unwrap();
        seed_cargo_home(&shared, &b).unwrap();
        // A job in slot a, then rust-cache's post step, which deletes the plain files in `bin`.
        for gone in ["bin/rustup.exe", "bin/rustc.exe", "bin/cargo-audit.exe"] {
            std::fs::remove_file(a.join(gone)).unwrap();
        }
        std::fs::write(a.join("bin/from-the-job.exe"), "x").unwrap();
        std::fs::write(a.join("config.toml"), "planted").unwrap();
        std::fs::write(a.join("credentials.toml"), "token").unwrap();
        std::fs::create_dir_all(a.join("registry/src")).unwrap();
        std::fs::write(a.join("registry/src/lib.rs"), "downloaded").unwrap();
        for kept in [&shared, &b] {
            assert_eq!(read(kept.join("bin/rustup.exe")).unwrap(), "rustup");
            assert_eq!(read(kept.join("bin/cargo-audit.exe")).unwrap(), "audit");
        }
        // The next job in slot a.
        seed_cargo_home(&shared, &a).unwrap();
        for name in RUSTUP_PROXIES.iter().chain(&["rustup"]) {
            let p = a.join(format!("bin/{name}.exe"));
            assert_eq!(read(p).as_deref(), Some("rustup"), "{name}");
        }
        assert_eq!(read(a.join("bin/cargo-audit.exe")).unwrap(), "audit");
        assert_eq!(read(a.join("bin/from-the-job.exe")), None);
        assert_eq!(read(a.join(".crates.toml")).unwrap(), "tracked");
        assert_eq!(read(a.join("config.toml")).unwrap(), "[net]\n");
        assert_eq!(read(a.join("credentials.toml")), None);
        assert_eq!(read(a.join("registry/src/lib.rs")).unwrap(), "downloaded");
        // The proxies are the slot's rustup under other names, so what writes to it stays in the slot.
        let mut own = std::fs::OpenOptions::new()
            .append(true)
            .open(a.join("bin/rustup.exe"))
            .unwrap();
        own.write_all(b"+").unwrap();
        drop(own);
        assert_eq!(read(a.join("bin/cargo.exe")).unwrap(), "rustup+");
        assert_eq!(read(shared.join("bin/rustup.exe")).unwrap(), "rustup");
        assert_eq!(read(b.join("bin/cargo.exe")).unwrap(), "rustup");
    }

    #[test]
    fn a_read_only_file_does_not_stop_the_next_reset() {
        let t = tempfile::tempdir().unwrap();
        let shared = windows_shared(t.path());
        let a = t.path().join("a");
        seed_cargo_home(&shared, &a).unwrap();
        for file in ["config.toml", "bin/rustc.exe"] {
            let p = a.join(file);
            let mut perm = std::fs::metadata(&p).unwrap().permissions();
            perm.set_readonly(true);
            std::fs::set_permissions(&p, perm).unwrap();
        }
        seed_cargo_home(&shared, &a).unwrap();
        assert_eq!(read(a.join("config.toml")).unwrap(), "[net]\n");
    }

    #[test]
    fn seeding_a_windows_home_never_resets_the_shared_one() {
        let t = tempfile::tempdir().unwrap();
        let shared = windows_shared(t.path());
        let a = t.path().join("a");
        // A job can put a link to the shared home where the slot's home goes, or where its `bin` does.
        link_dir(&shared, &a).unwrap();
        seed_cargo_home(&shared, &a).unwrap();
        assert!(!is_link(&a));
        rm_rf(&a.join("bin")).unwrap();
        link_dir(&shared.join("bin"), &a.join("bin")).unwrap();
        seed_cargo_home(&shared, &a).unwrap();
        assert!(!is_link(&a.join("bin")));
        assert!(seed_cargo_home(&shared, &shared).is_err());
        assert_eq!(read(shared.join("bin/cargo.exe")).unwrap(), "shared proxy");
        assert_eq!(read(shared.join("config.toml")).unwrap(), "[net]\n");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn prepare_gives_a_windows_slot_its_cargo_home() {
        let t = tempfile::tempdir().unwrap();
        // A DevPlat slot: `prepare` needs no runner package for one.
        let mut c = super::devplat_tests::ctx(Platform::Windows, &[]);
        c.pool.env.clear();
        c.pool.sccache = false;
        c.pool.root = t.path().join("p").display().to_string();
        // Stands in for rustup, which `prepare` only asks for its version: Windows' own curl answers that.
        let bin = t.path().join(r"rust\cargo\bin");
        std::fs::create_dir_all(&bin).unwrap();
        let curl = format!(
            r"{}\System32\curl.exe",
            std::env::var("SystemRoot").unwrap()
        );
        std::fs::copy(curl, bin.join("rustup.exe")).unwrap();
        prepare(&c, &crate::github::Gh::new("no-gh")).await.unwrap();
        let home = c.slot_cargo_home().expect("no cargo home for the slot");
        assert!(Path::new(&home).join(r"bin\rustc.exe").is_file());
        let env = std::fs::read_to_string(Path::new(&c.dir()).join(".env")).unwrap();
        assert!(env.contains(&format!("CARGO_HOME={home}\n")), "{env}");
    }

    /// A shared home as `provision` leaves it, in a temp folder. `None` without bash or symlinks.
    struct Homes {
        bash: &'static str,
        t: tempfile::TempDir,
    }

    impl Homes {
        fn new() -> Option<Self> {
            let Some(bash) = bash() else {
                eprintln!("skipped: no bash");
                return None;
            };
            let h = Self {
                bash,
                t: tempfile::tempdir().unwrap(),
            };
            h.write("shared/bin/rustup", "rustup");
            h.write("shared/bin/cargo-audit", "audit");
            h.write("shared/.crates.toml", "tracked");
            h.write("shared/config.toml", "[net]\n");
            // rustup's proxies are links to it.
            let link = format!("cd '{}' && ln -s rustup cargo", h.path("shared/bin"));
            if run_bash(h.bash, &[], &link).0 != 0 {
                eprintln!("skipped: this account cannot create symlinks");
                return None;
            }
            Some(h)
        }

        fn path(&self, rel: &str) -> String {
            self.t
                .path()
                .join(rel)
                .display()
                .to_string()
                .replace('\\', "/")
        }

        fn write(&self, rel: &str, body: &str) {
            let p = self.t.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }

        fn read(&self, rel: &str) -> Option<String> {
            std::fs::read_to_string(self.t.path().join(rel)).ok()
        }

        fn is_link(&self, rel: &str) -> bool {
            std::fs::symlink_metadata(self.t.path().join(rel))
                .is_ok_and(|m| m.file_type().is_symlink())
        }

        fn seed(&self, home: &str) -> (i32, String) {
            let args = ["cargo-home", &self.path("shared"), &self.path(home)];
            run_bash(self.bash, &args, SLOT_SH)
        }
    }

    #[test]
    fn a_job_can_clean_its_cargo_home_without_harming_anyone_else() {
        let Some(h) = Homes::new() else { return };
        for slot in ["a", "b"] {
            let (rc, o) = h.seed(slot);
            assert_eq!(rc, 0, "{o}");
        }
        // What a job and rust-cache's post step do in slot a.
        for gone in ["a/bin/rustup", "a/bin/cargo-audit"] {
            std::fs::remove_file(h.t.path().join(gone)).unwrap();
        }
        h.write("a/bin/from-the-job", "x");
        h.write("a/config.toml", "planted");
        h.write("a/credentials.toml", "token");
        h.write("a/registry/src/crate/lib.rs", "downloaded");
        for kept in ["shared", "b"] {
            assert_eq!(h.read(&format!("{kept}/bin/rustup")).unwrap(), "rustup");
            assert_eq!(h.read(&format!("{kept}/bin/cargo-audit")).unwrap(), "audit");
        }
        // The next job in slot a.
        let (rc, o) = h.seed("a");
        assert_eq!(rc, 0, "{o}");
        assert_eq!(h.read("a/bin/rustup").unwrap(), "rustup");
        assert_eq!(h.read("a/bin/cargo-audit").unwrap(), "audit");
        assert!(h.is_link("a/bin/cargo"), "the proxy is not a link");
        assert_eq!(h.read("a/bin/cargo").unwrap(), "rustup");
        // `cargo install` of a preinstalled tool stays a no-op: the record comes with the program.
        assert_eq!(h.read("a/.crates.toml").unwrap(), "tracked");
        assert_eq!(h.read("a/config.toml").unwrap(), "[net]\n");
        assert_eq!(h.read("a/bin/from-the-job"), None);
        assert_eq!(h.read("a/credentials.toml"), None);
        // Downloads are kept from job to job.
        assert_eq!(h.read("a/registry/src/crate/lib.rs").unwrap(), "downloaded");
    }

    #[test]
    fn seeding_never_resets_the_shared_home() {
        let Some(h) = Homes::new() else { return };
        // A job can put a link to the shared home where the slot's home goes.
        let link = format!("ln -s '{}' '{}'", h.path("shared"), h.path("a"));
        assert_eq!(run_bash(h.bash, &[], &link).0, 0);
        let (rc, o) = h.seed("a");
        assert_eq!(rc, 0, "{o}");
        assert!(!h.is_link("a"));
        let (rc, o) = h.seed("shared");
        assert_ne!(rc, 0, "{o}");
        assert_eq!(h.read("shared/bin/cargo-audit").unwrap(), "audit");
    }
}

/// The Windows health check has to see what a job sees. `Command` looks a bare program name up on the daemon's own
/// `PATH` when the child's has none, so the account's Rust can answer for a slot that has none.
#[cfg(all(test, windows))]
mod win_health_tests {
    use super::rustup_home_tests::slot;
    use super::*;

    /// A slot whose `PATH` is one folder of the test's own. The test process has Rust on its `PATH`, as the daemon does.
    fn slot_with_path(t: &Path) -> (SlotCtx, PathBuf) {
        let bin = t.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let mut c = slot(Platform::Windows, 1);
        c.pool.root = t.join("p").display().to_string();
        c.pool.sccache = false;
        c.pool.env.insert("PATH".into(), bin.display().to_string());
        // Whatever is run by mistake must not go off and download a toolchain.
        c.pool
            .env
            .insert("RUSTUP_DIST_SERVER".into(), "http://127.0.0.1:9".into());
        std::fs::create_dir_all(Path::new(&c.dir()).join("_work")).unwrap();
        (c, bin)
    }

    fn check<'a>(checks: &'a [CheckResult], name: &str) -> &'a CheckResult {
        checks.iter().find(|c| c.name == name).unwrap()
    }

    #[tokio::test]
    async fn a_program_missing_from_the_slot_path_fails_its_check() {
        let t = tempfile::tempdir().unwrap();
        let (c, _) = slot_with_path(t.path());
        let checks = win_health(&c, true).await;
        for name in ["rustup", "rust:stable-msvc", "cargo-build"] {
            let k = check(&checks, name);
            assert_eq!(k.status, "fail", "{name}: {}", k.detail);
            assert!(
                k.detail.contains("on the slot PATH"),
                "{name}: {}",
                k.detail
            );
        }
    }

    #[tokio::test]
    async fn the_program_checked_is_the_one_on_the_slot_path() {
        let t = tempfile::tempdir().unwrap();
        let (c, bin) = slot_with_path(t.path());
        for p in ["rustup", "rustc"] {
            std::fs::write(
                bin.join(format!("{p}.cmd")),
                format!("@echo {p} from the slot\r\n"),
            )
            .unwrap();
        }
        let checks = win_health(&c, false).await;
        for (name, p) in [("rustup", "rustup"), ("rust:stable-msvc", "rustc")] {
            let k = check(&checks, name);
            assert_eq!(k.status, "ok", "{name}: {}", k.detail);
            assert_eq!(k.detail, format!("{p} from the slot"));
        }
    }
}

/// Every job of every slot runs as one user, so a job can write, replace or symlink anything in a slot directory
/// and in that user's home. Root does no file work there: a planted symlink would send a write anywhere, and a file
/// a job wrote would be run or sourced as root.
#[cfg(test)]
mod root_boundary_tests {
    use super::rustup_home_tests::{bash, run_bash};
    use super::*;

    /// `id` says who the script is (`AR_UID`). `runuser` notes the hand-over and, unless `AR_RECORD_ONLY` is set,
    /// runs the command as that user would. The rest keep real tools and a real `chown` out of the test.
    const STUBS: [(&str, &str); 9] = [
        ("id", "#!/bin/sh\nif [ -n \"${2:-}\" ]; then if [ \"$2\" = root ]; then echo 0; else echo 1000; fi; else echo \"$AR_UID\"; fi\n"),
        ("runuser", "#!/bin/sh\necho \"runuser $*\" >> \"$AR_LOG\"\n[ -z \"$AR_RECORD_ONLY\" ] || exit 0\nshift 3\nAR_UID=1000 exec \"$@\"\n"),
        ("chown", "#!/bin/sh\necho \"chown $*\" >> \"$AR_LOG\"\n"),
        ("getent", "#!/bin/sh\necho \"u:x:1000:1000::$AR_HOME:/bin/bash\"\n"),
        ("sudo", "#!/bin/sh\nexit 0\n"),
        ("pkg-config", "#!/bin/sh\nexit 0\n"),
        ("rustup", "#!/bin/sh\necho stub\n"),
        ("rustc", "#!/bin/sh\necho stub\n"),
        ("cargo", "#!/bin/sh\necho ar-probe-ok\n"),
    ];

    struct Sandbox {
        bash: &'static str,
        t: tempfile::TempDir,
    }

    impl Sandbox {
        /// A slot directory `slot/1`, `slot.sh` and the stubs.
        fn new() -> Option<Self> {
            let Some(bash) = bash() else {
                eprintln!("skipped: no bash");
                return None;
            };
            let s = Self {
                bash,
                t: tempfile::Builder::new()
                    .prefix("ar-root-")
                    .tempdir()
                    .unwrap(),
            };
            s.write("slot.sh", &SLOT_SH.replace('\r', ""));
            for (name, body) in STUBS {
                s.write(&format!("stubs/{name}"), body);
            }
            std::fs::create_dir_all(s.t.path().join("home")).unwrap();
            std::fs::create_dir_all(s.t.path().join("slot/1/_work")).unwrap();
            Some(s)
        }

        fn path(&self, rel: &str) -> String {
            self.t
                .path()
                .join(rel)
                .display()
                .to_string()
                .replace('\\', "/")
        }

        fn write(&self, rel: &str, body: &str) {
            let p = self.t.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, body).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }

        fn read(&self, rel: &str) -> String {
            std::fs::read_to_string(self.t.path().join(rel)).unwrap_or_default()
        }

        fn exists(&self, rel: &str) -> bool {
            std::fs::symlink_metadata(self.t.path().join(rel)).is_ok()
        }

        /// What a job does: put a symlink to `victim` where a slot file goes. A plain file where links are refused.
        fn plant_link(&self, rel: &str) {
            let (victim, link) = (self.path("victim"), self.path(rel));
            let cmd = format!("ln -s '{victim}' '{link}' 2>/dev/null || cp '{victim}' '{link}'");
            let (rc, o) = run_bash(self.bash, &[], &cmd);
            assert_eq!(rc, 0, "{o}");
        }

        /// Runs `script` (in the sandbox) with the stubs first on PATH, as `uid`, with `stdin`.
        fn run(
            &self,
            script: &str,
            uid: u32,
            record_only: bool,
            stdin: &str,
            args: &[&str],
        ) -> (i32, String) {
            self.write("stdin", stdin);
            let driver = format!(
                "export AR_LOG='{log}' AR_UID={uid} AR_RECORD_ONLY='{record}'\n\
                 export AR_HOME=\"$(cd '{home}' && pwd)\"\n\
                 PATH=\"$(cd '{stubs}' && pwd):$PATH\"\n\
                 bash '{script}' \"$@\" < '{stdin}'\n",
                log = self.path("log"),
                record = if record_only { "1" } else { "" },
                home = self.path("home"),
                stubs = self.path("stubs"),
                script = self.path(script),
                stdin = self.path("stdin"),
            );
            run_bash(self.bash, args, &driver)
        }

        /// The hand-overs and `chown`s since the last call.
        fn take_log(&self) -> String {
            let l = self.read("log");
            let _ = std::fs::remove_file(self.t.path().join("log"));
            l
        }

        /// Everything in the slot directory and the file a job aims at.
        fn snapshot(&self) -> BTreeMap<String, String> {
            fn walk(p: &Path, out: &mut BTreeMap<String, String>) {
                let m = std::fs::symlink_metadata(p).unwrap();
                let what = if m.file_type().is_symlink() {
                    format!("-> {}", std::fs::read_link(p).unwrap().display())
                } else if m.is_dir() {
                    for e in std::fs::read_dir(p).unwrap() {
                        walk(&e.unwrap().path(), out);
                    }
                    "dir".into()
                } else {
                    std::fs::read_to_string(p).unwrap()
                };
                out.insert(p.display().to_string(), what);
            }
            let mut out = BTreeMap::new();
            walk(&self.t.path().join("slot"), &mut out);
            walk(&self.t.path().join("victim"), &mut out);
            out
        }
    }

    /// The slot directory as a job can leave it, aimed at `victim`.
    fn booby_trapped() -> Option<Sandbox> {
        let s = Sandbox::new()?;
        s.write("victim", "root's file\n");
        s.plant_link("slot/1/.env");
        s.plant_link("slot/1/.path");
        s.write("slot/1/.runner", "{\"agentId\": 1}\n");
        s.write("slot/1/_work/left-over", "x");
        Some(s)
    }

    #[test]
    fn as_root_slot_sh_hands_over_to_the_slot_user_before_touching_anything() {
        let Some(s) = booby_trapped() else { return };
        let d = s.path("slot/1");
        let before = s.snapshot();
        for args in [
            &["prepare", "gh-runner", &d, "-", "-"][..],
            &["health", "gh-runner", &d, "1", "1", "0", "0"],
            &[
                "config",
                "gh-runner",
                &d,
                "https://example.invalid/r",
                "n",
                "l",
                "0",
            ],
            &["sccache-stats", "gh-runner", &d, "4226"],
        ] {
            let (rc, o) = s.run("slot.sh", 0, true, "PATH=/usr/bin\n", args);
            assert_eq!(rc, 0, "{}: {o}", args[0]);
            assert_eq!(
                s.take_log(),
                format!(
                    "runuser -u gh-runner -- bash {} {}\n",
                    s.path("slot.sh"),
                    args.join(" ")
                ),
                "{}",
                args[0]
            );
            assert_eq!(s.snapshot(), before, "{} touched the slot as root", args[0]);
        }
    }

    #[test]
    fn a_slot_user_that_is_root_is_refused() {
        let Some(s) = booby_trapped() else { return };
        let before = s.snapshot();
        let (rc, o) = s.run(
            "slot.sh",
            0,
            true,
            "",
            &["prepare", "root", &s.path("slot/1"), "-", "-"],
        );
        assert_ne!(rc, 0, "{o}");
        assert_eq!(s.take_log(), "");
        assert_eq!(s.snapshot(), before);
    }

    #[test]
    fn prepare_through_the_hand_over_replaces_what_a_job_left() {
        let Some(s) = booby_trapped() else { return };
        let env = "A=1\r\nPATH=/x/bin:/y\n";
        let (rc, o) = s.run(
            "slot.sh",
            0,
            false,
            env,
            &["prepare", "gh-runner", &s.path("slot/1"), "-", "-"],
        );
        assert_eq!(rc, 0, "{o}");
        assert!(o.contains("prepared"), "{o}");
        assert_eq!(
            s.read("victim"),
            "root's file\n",
            "written through a job's link"
        );
        assert_eq!(s.read("slot/1/.env"), "A=1\nPATH=/x/bin:/y\n");
        assert_eq!(s.read("slot/1/.path"), "/x/bin:/y\n");
        assert!(!s.exists("slot/1/.runner") && !s.exists("slot/1/_work/left-over"));
        assert!(s.exists("slot/1/_work") && s.exists("slot/1/_tmp"));
        assert!(!s.take_log().contains("chown"));
    }

    #[test]
    fn prepare_sets_up_the_cargo_home_it_is_given() {
        let Some(s) = Sandbox::new() else { return };
        s.write("home/.cargo/bin/cargo-audit", "x");
        let (d, cargo) = (s.path("slot/1"), s.path("cargo"));
        let args = ["prepare", "gh-runner", &d, "-", "-", &cargo];
        let (rc, o) = s.run("slot.sh", 0, false, "PATH=/x\n", &args);
        assert_eq!(rc, 0, "{o}");
        assert_eq!(s.read("cargo/bin/cargo-audit"), "x");
    }

    #[test]
    fn config_through_the_hand_over_registers_with_the_token() {
        let Some(s) = Sandbox::new() else { return };
        s.write(
            "slot/1/config.sh",
            "#!/bin/sh\n[ \"$ACTIONS_RUNNER_INPUT_TOKEN\" = tok ] && echo '{\"agentId\": 7}' > .runner\n",
        );
        let d = s.path("slot/1");
        let args = [
            "config",
            "gh-runner",
            &d,
            "https://example.invalid/r",
            "n",
            "l",
            "0",
        ];
        let (rc, o) = s.run("slot.sh", 0, false, "tok\n", &args);
        assert_eq!(rc, 0, "{o}");
        assert!(o.contains("agentId=7"), "{o}");
    }

    #[test]
    fn health_takes_the_slot_environment_from_the_supervisor_not_from_the_slot() {
        let Some(s) = Sandbox::new() else { return };
        let mark = s.path("sourced");
        s.write(
            "slot/1/.env",
            &format!("touch '{mark}'\nRUSTC_WRAPPER=/from/a/job\n"),
        );
        let env = format!(
            "RUSTC_WRAPPER=/from/the/supervisor\nSCCACHE_DIR={}\nSCCACHE_SERVER_PORT=1\n",
            s.path("sccache")
        );
        let args = ["health", "gh-runner", &s.path("slot/1"), "1", "0", "1", "0"];
        let (_, o) = s.run("slot.sh", 1000, false, &env, &args);
        assert!(!s.exists("sourced"), "the slot's .env was run: {o}");
        assert!(
            o.contains("RUSTC_WRAPPER=/from/the/supervisor not executable"),
            "{o}"
        );
        assert!(
            o.contains("ok\tbash\t") && o.contains("ok\tworkdir\t"),
            "{o}"
        );
    }

    #[test]
    fn the_primer_self_heal_does_not_run_a_slot_users_program_as_root() {
        // A job can replace the primer; running it "to see whether it works" runs the job's program.
        let Some(s) = Sandbox::new() else { return };
        s.write(
            "home/.cargo/bin/rustup",
            &format!("#!/bin/sh\ntouch '{}'\n", s.path("ran")),
        );
        s.write(
            "heal.sh",
            &wsl_heal_script("gh-runner").replace("/home/gh-runner", &s.path("home")),
        );
        let (rc, o) = s.run("heal.sh", 0, true, "", &[]);
        assert_ne!(rc, 0, "{o}");
        assert!(!s.exists("ran"), "root ran the slot user's primer");
        let (rc, o) = s.run("heal.sh", 1000, true, "", &[]);
        assert_eq!(rc, 0, "{o}");
        assert!(s.exists("ran"));
    }

    #[test]
    fn provision_sh_leaves_the_slot_users_files_to_the_slot_user() {
        // Everything outside `sudo -u "$U" -H bash -c '...'` runs as root.
        const AS_USER: &str = "sudo -u \"$U\" -H bash -c '";
        let (mut root, mut rest) = (String::new(), PROVISION_SH);
        while let Some((before, after)) = rest.split_once(AS_USER) {
            root.push_str(before);
            rest = after.split_once('\'').expect("unterminated quote").1;
        }
        root.push_str(rest);
        let code: Vec<&str> = root
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .collect();
        // The user's home, and fixed names in the world-writable /tmp.
        for bad in ["$H", "~", "/home/", "chown", "/tmp/"] {
            assert!(
                !code.iter().any(|l| l.contains(bad)),
                "provision.sh uses {bad} as root: {:?}",
                code.iter().filter(|l| l.contains(bad)).collect::<Vec<_>>()
            );
        }
    }
}

#[cfg(test)]
pub(crate) mod devplat_tests {
    use super::*;

    pub(crate) fn ctx(platform: Platform, labels: &[&str]) -> SlotCtx {
        let c = ar_core::config::Config::from_toml(include_str!(
            "../../ar-core/fixtures/reference.toml"
        ))
        .unwrap();
        let mut pool = c.pools[0].clone();
        pool.platform = platform;
        pool.labels = labels.iter().map(|s| s.to_string()).collect();
        SlotCtx {
            devplat: Some(DevplatCtx {
                url: "https://devplat.example".into(),
                pool: "farm".into(),
                credential_file: r"C:\secrets\farm.cred".into(),
                exe: r"C:\tools\devplat.exe".into(),
            }),
            plan: ar_core::config::SlotPlan {
                pool: pool.id.clone(),
                n: 1,
                name: "ar-h-farm-1".into(),
                cpus: vec![0, 1],
                memory_mb: 2048,
            },
            pool,
            host: "h".into(),
            runner_version: "1".into(),
            min_free_gb: 1,
            dynamic: false,
            env_cpus: None,
        }
    }

    #[test]
    fn windows_claim_command_is_one_ephemeral_job() {
        let a = ctx(Platform::Windows, &["gpu", "linux"])
            .devplat_args()
            .unwrap();
        assert_eq!(
            a.join(" "),
            r"runner --claim --server https://devplat.example --pool farm --credential-file C:\secrets\farm.cred --name ar-h-farm-1 --labels gpu,linux --once"
        );
    }
    #[test]
    fn no_pool_labels_means_no_labels_flag_and_wsl_sees_a_mount_path() {
        let a = ctx(Platform::Wsl, &[]).devplat_args().unwrap();
        assert!(!a.contains(&"--labels".to_string()));
        assert!(a.contains(&"/mnt/c/secrets/farm.cred".to_string()));
        assert_eq!(a.last().unwrap(), "--once");
    }
    #[test]
    fn github_pools_have_no_devplat_command() {
        let mut c = ctx(Platform::Windows, &[]);
        c.devplat = None;
        assert!(c.devplat_args().is_none());
    }
    #[test]
    fn wsl_path_maps_drive_letters_only() {
        assert_eq!(wsl_path(r"D:\a\b.txt"), "/mnt/d/a/b.txt");
        assert_eq!(wsl_path("/etc/x"), "/etc/x");
    }
}
