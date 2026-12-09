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
                let path = format!(
                    r"C:\Program Files\Git\bin;C:\Program Files\Git\usr\bin;{b}\rust\cargo\bin;{b}\bin;{}",
                    keep.join(";")
                );
                e.insert("PATH".into(), path);
                e.insert("CARGO_HOME".into(), format!(r"{b}\rust\cargo"));
                e.insert("RUSTUP_HOME".into(), format!(r"{b}\rust\rustup"));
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
                let h = format!("/home/{}", self.user());
                e.insert("PATH".into(), format!("{h}/.cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"));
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

/// bash script (run as root in the distro) restoring the primer only when it is missing/broken.
fn wsl_heal_script(user: &str) -> String {
    let p = wsl_primer_path(user);
    format!(
        "P={p}\nif ! \"$P\" --version >/dev/null 2>&1; then\n  mkdir -p \"$(dirname \"$P\")\"\n  curl --proto '=https' --tlsv1.2 -sSf {} -o \"$P.tmp.$$\"\n  chmod +x \"$P.tmp.$$\" && mv \"$P.tmp.$$\" \"$P\"\n  chown {user}:{user} \"$P\"\nfi\n\"$P\" --version >/dev/null\n",
        rustup_init_url(Platform::Wsl)
    )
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
            let (rc, o) = wsl(
                ctx.distro(),
                "root",
                &[
                    "/opt/autorunners/slot.sh",
                    "prepare",
                    ctx.user(),
                    &ctx.dir(),
                    &pkg,
                ],
                Some(&ctx.env_file()),
                300,
            )
            .await?;
            if rc != 0 {
                bail!("prepare failed: {o}");
            }
            // Self-heal a missing/broken rustup primer (deleted under us once by job-time tooling;
            // the shims in ~/.cargo/bin dangle without it and every slot then fails health).
            let script = wsl_heal_script(ctx.user());
            let (rc, o) = wsl(ctx.distro(), "root", &["bash", "-c", &script], None, 180).await?;
            if rc != 0 {
                bail!("rustup primer self-heal failed: {o}");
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
            // Self-heal a missing/broken rustup primer (see the WSL note): without it the shims in
            // {base}\rust\cargo\bin dangle and health fails at `rustc +toolchain` / `cargo run`.
            {
                let primer = windows_primer_path(&ctx.base());
                let env = ctx.env();
                let cwd = d.display().to_string();
                // Probe the primer by absolute path, not by name: a stray `rustup` elsewhere on PATH
                // would report healthy while the cargo-bin shims (symlinks to this primer) dangle.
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
                None,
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
    let (_, o) = run_cmd(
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
    let (rc, o) = run_cmd("rustup", &["--version"], &env, &d, 60).await;
    if rc == 0 {
        r("ok", "rustup", o.lines().next().unwrap_or("").into())
    } else {
        r("fail", "rustup", o)
    }
    let (rc, o) = run_cmd(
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
        let (rc, o) = run_cmd(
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
            let env = ctx.env();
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
        assert!(s.contains("chown gh-runner:gh-runner"), "{s}");
        assert!(s.contains(".tmp.$$"), "{s}");
        assert!(s.contains("if ! \"$P\" --version"), "{s}");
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
