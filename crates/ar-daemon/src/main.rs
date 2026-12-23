//! autorunnersd: the AutoRunners supervisor service.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
mod agents;
mod autostart;
mod backend;
mod daemon;
mod devplat;
mod exec;
mod fabric;
mod github;
mod http;
mod power;
mod remotes;
mod store;
mod telemetry;
#[cfg(windows)]
mod win;

use ar_core::client::{data_dir, default_config_path, token_path};
use daemon::{Daemon, Desired};
use std::time::Duration;

pub fn new_token() -> String {
    use rand::Rng;
    let mut r = rand::rng();
    (0..32)
        .map(|_| format!("{:02x}", r.random::<u8>()))
        .collect()
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let cfg_path = args
        .iter()
        .position(|a| a == "--config")
        .and_then(|i| args.get(i + 1))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(default_config_path);
    // `--wake` (used by the "AutoRunners Wake" task): tell a running supervisor the PC woke up. If none is running,
    // fall through and become the supervisor (a fresh start health-checks and restarts every slot anyway).
    if args.iter().any(|a| a == "--wake") {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let told = rt.block_on(async {
            match ar_core::client::Client::discover() {
                Ok(c) if c.ping().await => c.op("simulate_resume", serde_json::json!({"reason": "Windows wake event (Power-Troubleshooter 1) via the AutoRunners Wake task"})).await.is_ok(),
                _ => false,
            }
        });
        if told {
            return Ok(());
        }
    }
    #[cfg(windows)]
    if !win::single_instance("Local\\AutoRunnersSupervisor") {
        return Ok(());
    }
    let data = data_dir();
    std::fs::create_dir_all(data.join("logs").join("slots"))?;
    let appender = tracing_appender::rolling::daily(data.join("logs"), "daemon.log");
    let (nb, _guard) = tracing_appender::non_blocking(appender);
    tracing_subscriber::fmt()
        .with_writer(nb)
        .with_ansi(false)
        .with_target(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    std::panic::set_hook(Box::new(|p| {
        tracing::error!("panic: {p}");
    }));
    let token = match std::fs::read_to_string(token_path()) {
        Ok(t) if t.trim().len() >= 32 => t.trim().to_string(),
        _ => {
            let t = new_token();
            std::fs::write(token_path(), &t)?;
            t
        }
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()?;
    rt.block_on(async move {
        let text = std::fs::read_to_string(&cfg_path)
            .map_err(|e| anyhow::anyhow!("cannot read config {}: {e}", cfg_path.display()))?;
        let cfg = ar_core::config::Config::from_toml(&text)?;
        let d = Daemon::new(cfg.clone(), cfg_path.clone(), data.clone(), token);
        d.ev(
            "lifecycle",
            "info",
            None,
            format!(
                "AutoRunners {} starting (config {}, pid {})",
                ar_core::VERSION,
                cfg_path.display(),
                std::process::id()
            ),
        );
        let probs = cfg.validate(d.host_cpus);
        let paused_file = data.join("supervisor-paused");
        let initial = if !probs.is_empty() {
            d.ev(
                "config",
                "error",
                None,
                format!(
                    "config has problems, slots stay paused: {}",
                    probs.join("; ")
                ),
            );
            Desired::PauseNow
        } else if paused_file.exists() {
            d.ev(
                "lifecycle",
                "info",
                None,
                "starting paused (paused by the user before the last shutdown)",
            );
            Desired::PauseNow
        } else {
            Desired::Run
        };
        let distros: std::collections::BTreeSet<String> =
            cfg.pools.iter().filter_map(|p| p.distro.clone()).collect();
        for di in distros {
            if let Err(e) = backend::install_wsl_scripts(&di).await {
                d.ev(
                    "lifecycle",
                    "error",
                    None,
                    format!("installing helper scripts into {di}: {e:#}"),
                );
            }
        }
        // Clean stale offline ar-* registrations left by a crash or power loss (before any slot registers).
        let repos: std::collections::BTreeSet<String> =
            cfg.pools.iter().map(|p| p.repo.clone()).collect();
        for r in repos {
            let _ = tokio::time::timeout(
                Duration::from_secs(60),
                exec::unregister(&d, &r, &[], Some("-")),
            )
            .await;
        }
        if probs.is_empty() {
            d.reconcile(initial);
        } else {
            d.reconcile(Desired::PauseNow);
        }
        // `reconcile` started those slots paused; say so in the event log.
        if probs.is_empty() && initial == Desired::Run {
            let (_, pools) = exec::paused_pools(&d);
            for p in pools {
                if d.slots.read().values().any(|s| s.status.read().pool == p) {
                    d.ev(
                        "lifecycle",
                        "info",
                        None,
                        format!(
                            "pool {p} stays paused (paused by the user before the last shutdown)"
                        ),
                    );
                }
            }
        }
        tokio::spawn(telemetry::run(d.clone()));
        tokio::spawn(d.clone().alloc_loop());
        power::start(d.clone());
        tokio::spawn(fabric::run(d.clone()));
        tokio::spawn(remotes::run(d.clone()));
        let d2 = d.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(20)).await;
            loop {
                if !d2.suspended.load(std::sync::atomic::Ordering::SeqCst) {
                    if let Err(e) = d2.scan().await {
                        d2.ev("recovery", "warn", None, format!("scan failed: {e}"));
                    }
                }
                let secs = d2.cfg.read().recovery.poll_secs.max(20);
                tokio::time::sleep(Duration::from_secs(secs)).await;
            }
        });
        http::serve(d).await
    })
}
