//! The one dispatcher behind every interface. REST, /api/v1/ops, the CLI, MCP, A2A and both ACPs call `execute`.
use crate::daemon::{Desired, D};
use ar_core::config::{AllocMode, Config, Mode, Pool, Remote, Repo};
use serde_json::{json, Value};

pub type R = Result<Value, String>;
fn e<E: std::fmt::Display>(x: E) -> String {
    x.to_string()
}
fn s<'a>(p: &'a Value, k: &str) -> Option<&'a str> {
    p.get(k).and_then(|v| v.as_str())
}
fn b(p: &Value, k: &str) -> Option<bool> {
    p.get(k).and_then(|v| v.as_bool())
}
fn u(p: &Value, k: &str) -> Option<u64> {
    p.get(k).and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    })
}

/// Apply a config change: validate against the budget, save to disk, reconcile slots.
fn apply(d: &D, new: Config, what: &str) -> R {
    let probs = new.validate(d.host_cpus);
    if !probs.is_empty() {
        return Err(format!("rejected: {}", probs.join("; ")));
    }
    d.save_config(&new).map_err(e)?;
    *d.cfg.write() = new.clone();
    d.evd(
        "config",
        "info",
        None,
        format!("config changed: {what}"),
        json!({"threads": new.total_threads(), "memory_mb": new.total_memory_mb()}),
    );
    let running = d
        .slots
        .read()
        .values()
        .any(|s| *s.desired.borrow() == Desired::Run);
    d.reconcile(if running {
        Desired::Run
    } else {
        Desired::PauseNow
    });
    Ok(
        json!({"applied": what, "threads": new.total_threads(), "max_threads": new.budget.max_threads, "memory_mb": new.total_memory_mb()}),
    )
}

pub async fn execute(d: &D, op: &str, p: Value) -> R {
    ar_core::ops::check_confirm(op, &p)?;
    // `host` names another machine: the operation runs there (docs/MULTI-HOST.md). Nothing below sees `host`.
    let p = match crate::remotes::route(d, op, p).await {
        crate::remotes::Routed::Done(r) => return r,
        crate::remotes::Routed::Local(p) => p,
    };
    let pool = s(&p, "pool").map(String::from);
    match op {
        "status" => Ok(serde_json::to_value(d.status()).unwrap()),
        "telemetry" => Ok(serde_json::to_value(d.telemetry.read().clone()).unwrap()),
        "config_get" => {
            let c = d.cfg.read().clone();
            Ok(
                json!({"path": d.cfg_path, "config": c, "toml": c.to_toml().unwrap_or_default(), "problems": c.validate(d.host_cpus), "plan": ar_core::config::plan(&c)}),
            )
        }
        "config_validate" => {
            let c: Config = parse_cfg(p.get("config"))?;
            Ok(
                json!({"problems": c.validate(d.host_cpus), "threads": c.total_threads(), "memory_mb": c.total_memory_mb(), "plan": ar_core::config::plan(&c)}),
            )
        }
        "config_set" => {
            let c: Config = parse_cfg(p.get("config"))?;
            let old = d.cfg.read().clone();
            let removes = old
                .repos
                .iter()
                .any(|r| !c.repos.iter().any(|x| x.slug == r.slug))
                || old
                    .pools
                    .iter()
                    .any(|q| !c.pools.iter().any(|x| x.id == q.id));
            if removes && b(&p, "confirm") != Some(true) {
                return Err("this config removes a repo or pool: repeat with confirm=true".into());
            }
            apply(d, c, "whole config replaced")
        }
        "start" | "resume" => {
            if let Some(pid) = &pool {
                if d.cfg.read().pool(pid).is_none() {
                    return Err(format!("no pool '{pid}'"));
                }
            }
            let n = d.set_desired(pool.as_deref(), Desired::Run);
            remember_paused(d, pool.as_deref(), false);
            d.ev(
                "lifecycle",
                "info",
                None,
                format!(
                    "{op} {} ({n} slots)",
                    pool.clone().unwrap_or("all pools".into())
                ),
            );
            Ok(json!({"slots": n}))
        }
        "pause" => {
            let drain = b(&p, "drain").unwrap_or(true);
            let n = d.set_desired(
                pool.as_deref(),
                if drain {
                    Desired::PauseDrain
                } else {
                    Desired::PauseNow
                },
            );
            remember_paused(d, pool.as_deref(), true);
            d.ev(
                "lifecycle",
                "info",
                None,
                format!(
                    "pause {} ({n} slots, {})",
                    pool.clone().unwrap_or("all pools".into()),
                    if drain {
                        "running jobs finish first"
                    } else {
                        "running jobs stopped"
                    }
                ),
            );
            Ok(json!({"slots": n, "drain": drain}))
        }
        "stop" => {
            let n = d.set_desired(pool.as_deref(), Desired::PauseNow);
            remember_paused(d, pool.as_deref(), true);
            d.ev(
                "lifecycle",
                "warn",
                None,
                format!(
                    "stop now: {} ({n} slots)",
                    pool.clone().unwrap_or("all pools".into())
                ),
            );
            Ok(json!({"slots": n}))
        }
        "health_check" => {
            let full = b(&p, "full").unwrap_or(true);
            let slot = s(&p, "slot").map(String::from);
            let targets: Vec<_> = d
                .slots
                .read()
                .values()
                .filter(|x| {
                    let st = x.status.read();
                    slot.as_ref().map(|n| &st.name == n).unwrap_or(true)
                        && pool.as_ref().map(|q| &st.pool == q).unwrap_or(true)
                })
                .cloned()
                .collect();
            if targets.is_empty() {
                return Err("no matching slot".into());
            }
            let mut out = vec![];
            for t in targets {
                let st = t.status.read().state.clone();
                use ar_core::model::SlotState::*;
                if matches!(st, Idle | Busy) {
                    // Running slots are re-checked before their next job (never interrupts a job).
                    t.health_full
                        .store(full, std::sync::atomic::Ordering::SeqCst);
                    out.push(json!({"slot": t.status.read().name, "scheduled": "before the next job (slot is registered/running)", "last": t.status.read().health}));
                } else {
                    let ctx = t.ctx.read().clone();
                    let _ = crate::backend::prepare(&ctx, &d.gh).await;
                    let rep = crate::backend::health(&ctx, full).await;
                    t.status.write().health = Some(rep.clone());
                    d.evd(
                        "health",
                        if rep.passed { "info" } else { "error" },
                        Some(&ctx.plan.name),
                        format!(
                            "manual health check {}",
                            if rep.passed { "passed" } else { "FAILED" }
                        ),
                        serde_json::to_value(&rep).unwrap(),
                    );
                    if matches!(st, Quarantined) {
                        t.health_now.notify_one();
                    }
                    out.push(json!({"slot": ctx.plan.name, "report": rep}));
                }
            }
            Ok(json!({"results": out}))
        }
        "pool_set" => {
            let id = pool.ok_or("pool is required")?;
            let mut c = d.cfg.read().clone();
            let pl = c
                .pools
                .iter_mut()
                .find(|x| x.id == id)
                .ok_or(format!("no pool '{id}'"))?;
            let mut what = vec![];
            if let Some(v) = u(&p, "count") {
                pl.count = v as u32;
                what.push(format!("count={v}"));
            }
            if let Some(v) = u(&p, "threads_per_runner") {
                pl.threads_per_runner = v as u32;
                what.push(format!("threads_per_runner={v}"));
            }
            if let Some(v) = p.get("priority").and_then(|v| v.as_i64()) {
                pl.priority = v.clamp(-1000, 1000) as i32;
                what.push(format!("priority={v}"));
            }
            if let Some(v) = u(&p, "max_threads_per_runner") {
                pl.max_threads_per_runner = if v == 0 { None } else { Some(v as u32) };
                what.push(format!("max_threads_per_runner={v}"));
            }
            if let Some(v) = u(&p, "memory_mb_per_runner") {
                pl.memory_mb_per_runner = v;
                what.push(format!("memory_mb_per_runner={v}"));
            }
            if let Some(v) = b(&p, "enabled") {
                pl.enabled = v;
                what.push(format!("enabled={v}"));
            }
            if let Some(v) = s(&p, "mode") {
                pl.mode = match v {
                    "live" => Mode::Live,
                    "probe" => Mode::Probe,
                    _ => return Err("mode must be live or probe".into()),
                };
                what.push(format!("mode={v}"));
            }
            if let Some(v) = p.get("labels").and_then(|v| v.as_array()) {
                pl.labels = v
                    .iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect();
                what.push("labels".into());
            }
            if what.is_empty() {
                return Err("nothing to change".into());
            }
            apply(d, c, &format!("pool {id}: {}", what.join(", ")))
        }
        "pool_add" => {
            let np: Pool =
                serde_json::from_value(p.get("pool").cloned().ok_or("pool object required")?)
                    .map_err(|x| format!("bad pool: {x}"))?;
            let mut c = d.cfg.read().clone();
            if c.pools.iter().any(|x| x.id == np.id) {
                return Err(format!("pool '{}' exists", np.id));
            }
            let id = np.id.clone();
            c.pools.push(np);
            apply(d, c, &format!("pool {id} added"))
        }
        "pool_remove" => {
            let id = pool.ok_or("pool is required")?;
            let mut c = d.cfg.read().clone();
            let repo = c.pool(&id).ok_or(format!("no pool '{id}'"))?.repo.clone();
            c.pools.retain(|x| x.id != id);
            let r = apply(d, c, &format!("pool {id} removed"))?;
            forget_paused(d, &id);
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            let gone = unregister(d, &repo, &[], Some(&format!("-{id}-"))).await;
            Ok(json!({"applied": r, "unregistered": gone}))
        }
        "repo_add" => {
            let slug = s(&p, "repo").ok_or("repo is required")?.trim().to_string();
            let mut c = d.cfg.read().clone();
            if c.repos.iter().any(|r| r.slug.eq_ignore_ascii_case(&slug)) {
                return Err(format!("repo {slug} is already configured"));
            }
            d.gh.api("GET", &format!("repos/{slug}"))
                .await
                .map_err(|x| format!("cannot read {slug} on GitHub: {x}"))?;
            c.repos.push(Repo {
                enabled: b(&p, "enabled").unwrap_or(true),
                ..Repo::github(&slug)
            });
            apply(d, c, &format!("repo {slug} added"))
        }
        "repo_remove" => {
            let slug = s(&p, "repo").ok_or("repo is required")?.replace('~', "/");
            let mut c = d.cfg.read().clone();
            if !c.repos.iter().any(|r| r.slug == slug) {
                return Err(format!("repo {slug} is not configured"));
            }
            c.repos.retain(|r| r.slug != slug);
            c.pools.retain(|x| x.repo != slug);
            let r = apply(d, c, &format!("repo {slug} removed"))?;
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            let gone = unregister(d, &slug, &[], None).await;
            Ok(json!({"applied": r, "unregistered": gone}))
        }
        "github_runners" => {
            let slug = s(&p, "repo").ok_or("repo is required")?.replace('~', "/");
            let v = d.gh.runners(&slug).await.map_err(e)?;
            Ok(json!(v.iter().map(|r| json!({"id": r["id"], "name": r["name"], "os": r["os"], "status": r["status"], "busy": r["busy"], "labels": r["labels"].as_array().map(|a| a.iter().filter_map(|l| l["name"].as_str()).collect::<Vec<_>>()).unwrap_or_default()})).collect::<Vec<_>>()))
        }
        "unregister_stale" => {
            let slug = s(&p, "repo").ok_or("repo is required")?.replace('~', "/");
            let also: Vec<String> = p
                .get("also")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!({"unregistered": unregister(d, &slug, &also, None).await}))
        }
        "jobs" => {
            let lim = u(&p, "limit").unwrap_or(200) as usize;
            let slot = s(&p, "slot");
            let repo = s(&p, "repo");
            let l = d.jobs.list.lock();
            let v: Vec<_> = l
                .iter()
                .filter(|j| {
                    slot.map(|x| j.slot == x).unwrap_or(true)
                        && repo.map(|x| j.repo == x).unwrap_or(true)
                })
                .cloned()
                .collect();
            let skip = v.len().saturating_sub(lim);
            Ok(serde_json::to_value(&v[skip..]).unwrap())
        }
        "events" => Ok(serde_json::to_value(d.events.list(
            u(&p, "since").unwrap_or(0),
            s(&p, "kind"),
            u(&p, "limit").unwrap_or(300) as usize,
        ))
        .unwrap()),
        "log_sources" => {
            let mut v = vec!["daemon".to_string()];
            v.extend(d.slots.read().keys().cloned());
            Ok(json!(v))
        }
        "logs" => {
            let src = s(&p, "source").unwrap_or("daemon");
            let q = s(&p, "query").map(|x| x.to_lowercase());
            let lvl = s(&p, "level").map(|x| x.to_uppercase());
            let lim = u(&p, "limit").unwrap_or(500) as usize;
            let path = if src == "daemon" {
                let dir = d.data.join("logs");
                let mut f: Vec<_> = std::fs::read_dir(&dir)
                    .map(|r| {
                        r.filter_map(|x| x.ok())
                            .map(|x| x.path())
                            .filter(|p| {
                                p.file_name()
                                    .map(|n| n.to_string_lossy().starts_with("daemon.log"))
                                    .unwrap_or(false)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                f.sort();
                f.pop().ok_or("no daemon log yet")?
            } else {
                if !d.slots.read().contains_key(src) {
                    return Err(format!("unknown log source '{src}'"));
                }
                d.data.join("logs").join("slots").join(format!("{src}.log"))
            };
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            let lines: Vec<&str> = text
                .lines()
                .filter(|l| {
                    q.as_ref()
                        .map(|q| l.to_lowercase().contains(q))
                        .unwrap_or(true)
                        && lvl
                            .as_ref()
                            .map(|lv| l.contains(lv.as_str()))
                            .unwrap_or(true)
                })
                .collect();
            let skip = lines.len().saturating_sub(lim);
            Ok(
                json!({"source": src, "path": path, "total_matches": lines.len(), "lines": lines[skip..]}),
            )
        }
        "recovery_scan" => d.scan().await.map_err(e),
        "rerun_infra" => {
            let slug = s(&p, "repo").ok_or("repo is required")?.replace('~', "/");
            let id = u(&p, "run_id").ok_or("run_id is required")?;
            rerun_infra(d, &slug, id, b(&p, "dry_run").unwrap_or(false)).await
        }
        "simulate_suspend" => {
            d.on_suspend("simulated (API)").await;
            Ok(json!({"suspended": true}))
        }
        "simulate_resume" => {
            let r = s(&p, "reason").unwrap_or("simulated (API)").to_string();
            let d2 = d.clone();
            tokio::spawn(async move { d2.on_resume(&r).await });
            Ok(json!({"resuming": true}))
        }
        "interfaces" => Ok(serde_json::to_value(crate::http::interfaces(d)).unwrap()),
        "interfaces_set" => {
            let mut c = d.cfg.read().clone();
            if b(&p, "rest") == Some(false) && b(&p, "confirm") != Some(true) {
                return Err(
                    "turning REST off disconnects the GUI and CLI: repeat with confirm=true".into(),
                );
            }
            for (k, f) in [
                ("mcp_http", &mut c.interfaces.mcp_http),
                ("a2a", &mut c.interfaces.a2a),
                ("acp_comm", &mut c.interfaces.acp_comm),
                ("rest", &mut c.interfaces.rest),
            ] {
                if let Some(v) = b(&p, k) {
                    *f = v;
                }
            }
            apply(d, c, "interfaces changed")
        }
        "allocation" => {
            let a = d.cfg.read().allocation.clone();
            let t = d.telemetry.read().clone();
            Ok(
                json!({"mode": a.mode, "tick_secs": a.tick_secs, "thread_budget": t.thread_budget, "threads_allocated": t.threads_allocated, "slots": t.slot_threads}),
            )
        }
        "allocation_set" => {
            let mut c = d.cfg.read().clone();
            let mut what = vec![];
            if let Some(v) = s(&p, "mode") {
                c.allocation.mode = match v {
                    "dynamic" => AllocMode::Dynamic,
                    "static" => AllocMode::Static,
                    _ => return Err("mode must be dynamic or static".into()),
                };
                what.push(format!("mode={v}"));
            }
            if let Some(v) = u(&p, "tick_secs") {
                c.allocation.tick_secs = v;
                what.push(format!("tick_secs={v}"));
            }
            if what.is_empty() {
                return Err("nothing to change".into());
            }
            apply(d, c, &format!("allocation: {}", what.join(", ")))
        }
        "fabric" => Ok(serde_json::to_value(d.fabric.snapshot(&d.cfg.read().fabric)).unwrap()),
        "fabric_set" => {
            let mut c = d.cfg.read().clone();
            if let Some(v) = b(&p, "enabled") {
                c.fabric.enabled = v;
            }
            for (k, f) in [
                ("url", &mut c.fabric.url),
                ("token_file", &mut c.fabric.token_file),
                ("node", &mut c.fabric.node),
                ("program", &mut c.fabric.program),
            ] {
                if let Some(v) = s(&p, k) {
                    *f = v.trim().to_string();
                }
            }
            let r = apply(d, c, "fabric changed")?;
            d.fabric.wake.notify_one();
            Ok(r)
        }
        "token_rotate" => {
            let t = crate::new_token();
            std::fs::write(ar_core::client::token_path(), &t).map_err(e)?;
            *d.token.write() = t;
            d.ev(
                "interface",
                "warn",
                None,
                "API token rotated; clients re-read it from the token file",
            );
            Ok(json!({"rotated": true, "token_file": ar_core::client::token_path()}))
        }
        "updates_check" => {
            let cur = d.cfg.read().host.runner_version.clone();
            let lr =
                d.gh.latest_release("actions/runner")
                    .await
                    .unwrap_or_default();
            let ls =
                d.gh.latest_release("mozilla/sccache")
                    .await
                    .unwrap_or_default();
            Ok(
                json!({"runner": {"installed": cur, "latest": lr, "update_available": !lr.is_empty() && lr != cur}, "sccache": {"installed": "0.21.0", "latest": ls}, "autorunners": {"installed": ar_core::VERSION}}),
            )
        }
        "update_runner" => {
            let v = s(&p, "version")
                .ok_or("version is required")?
                .trim_start_matches('v')
                .to_string();
            let mut c = d.cfg.read().clone();
            c.host.runner_version = v.clone();
            // Slot dirs reinstall the runner on their next cycle (prepare sees the version change).
            for s in d.slots.read().values() {
                let dir = s.ctx.read().dir();
                if s.ctx.read().pool.platform == ar_core::config::Platform::Windows {
                    let _ = crate::backend::rm_rf(&std::path::Path::new(&dir).join("bin"));
                    let _ = crate::backend::rm_rf(&std::path::Path::new(&dir).join("externals"));
                }
            }
            apply(d, c, &format!("runner version -> {v}"))
        }
        "provision" => {
            let id = pool.ok_or("pool is required")?;
            let cfg = d.cfg.read().clone();
            let pl = cfg.pool(&id).ok_or(format!("no pool '{id}'"))?.clone();
            let ctx = crate::backend::SlotCtx {
                pool: pl.clone(),
                plan: ar_core::config::SlotPlan {
                    pool: id.clone(),
                    n: 1,
                    name: pl.runner_name(&cfg.host.name, 1),
                    cpus: (0..pl.threads_per_runner).collect(),
                    memory_mb: pl.memory_mb_per_runner,
                },
                host: cfg.host.name.clone(),
                runner_version: cfg.host.runner_version.clone(),
                min_free_gb: cfg.health.min_free_disk_gb,
                dynamic: false,
                env_cpus: None,
                devplat: crate::backend::DevplatCtx::for_pool(&cfg, &pl),
            };
            d.ev("lifecycle", "info", None, format!("provisioning pool {id}"));
            let out = crate::backend::provision(&ctx, &d.gh).await.map_err(|x| {
                d.ev(
                    "lifecycle",
                    "error",
                    None,
                    format!("provisioning {id} failed: {x:#}"),
                );
                x.to_string()
            })?;
            d.ev("lifecycle", "info", None, format!("provisioned pool {id}"));
            Ok(json!({"pool": id, "log": out}))
        }
        "fleet" => Ok(crate::remotes::fleet(d)),
        "remote_add" => {
            let r: Remote = serde_json::from_value(json!({
                "name": s(&p, "name").ok_or("name is required")?,
                "url": s(&p, "url").ok_or("url is required")?,
                "ssh": s(&p, "ssh").unwrap_or(""),
                "remote_bind": s(&p, "remote_bind").unwrap_or("127.0.0.1:47800"),
                "token_file": s(&p, "token_file").ok_or("token_file is required")?,
                "enabled": b(&p, "enabled").unwrap_or(true),
            }))
            .map_err(|x| format!("bad remote: {x}"))?;
            let mut c = d.cfg.read().clone();
            if c.remote(&r.name).is_some() {
                return Err(format!("remote '{}' exists", r.name));
            }
            let name = r.name.clone();
            c.remotes.push(r);
            let out = apply(d, c, &format!("remote {name} added"))?;
            d.remotes.wake.notify_one();
            Ok(out)
        }
        "remote_remove" => {
            let name = s(&p, "name").ok_or("name is required")?.to_string();
            let mut c = d.cfg.read().clone();
            if c.remote(&name).is_none() {
                return Err(format!("no remote '{name}'"));
            }
            c.remotes.retain(|r| !r.name.eq_ignore_ascii_case(&name));
            let out = apply(d, c, &format!("remote {name} removed"))?;
            d.remotes.wake.notify_one();
            Ok(out)
        }
        "pool_move" => crate::remotes::pool_move(d, &p).await,
        "autostart" => crate::autostart::run(d, b(&p, "install").unwrap_or(false))
            .await
            .map_err(e),
        _ => Err(format!("unknown operation '{op}'")),
    }
}

fn parse_cfg(v: Option<&Value>) -> Result<Config, String> {
    match v {
        Some(Value::String(t)) => Config::from_toml(t).map_err(|x| format!("bad TOML: {x}")),
        Some(o @ Value::Object(_)) => {
            serde_json::from_value(o.clone()).map_err(|x| format!("bad config: {x}"))
        }
        _ => Err("config (object or TOML string) is required".into()),
    }
}

/// Deletes offline registrations: AutoRunners' own (ar-<host>-..., optionally only ones containing `only`)
/// and any names listed explicitly. Never touches online/busy runners.
pub async fn unregister(d: &D, repo: &str, also: &[String], only: Option<&str>) -> Value {
    let prefix = format!("ar-{}-", d.cfg.read().host.name.to_lowercase());
    let live: Vec<String> = d.slots.read().keys().cloned().collect();
    let mut out = vec![];
    match d.gh.runners(repo).await {
        Err(x) => return json!({"error": x.to_string()}),
        Ok(rs) => {
            for r in rs {
                let name = r["name"].as_str().unwrap_or("");
                let id = r["id"].as_u64().unwrap_or(0);
                let ours = name.starts_with(&prefix)
                    && only.map(|o| name.contains(o)).unwrap_or(true)
                    && (only.is_some() || !live.contains(&name.to_string()));
                let listed = also.iter().any(|a| a == name);
                if !(ours || listed) {
                    continue;
                }
                if r["status"].as_str() == Some("online") || r["busy"].as_bool() == Some(true) {
                    out.push(json!({"name": name, "skipped": "online or busy"}));
                    continue;
                }
                match d.gh.delete_runner(repo, id).await {
                    Ok(_) => {
                        d.ev(
                            "lifecycle",
                            "info",
                            None,
                            format!("unregistered {name} (id {id}) from {repo}"),
                        );
                        out.push(json!({"name": name, "id": id, "deleted": true}));
                    }
                    Err(x) => out.push(json!({"name": name, "id": id, "error": x.to_string()})),
                }
            }
        }
    }
    json!(out)
}

async fn rerun_infra(d: &D, repo: &str, id: u64, dry: bool) -> R {
    let cfg = d.cfg.read().clone();
    let forge = d.forge_for(&cfg, repo);
    let jobs = forge.list_jobs(repo, id).await.map_err(e)?;
    if jobs
        .iter()
        .any(|j| j["status"].as_str().is_some_and(|s| s != "completed"))
    {
        return Err(format!(
            "run {id} is still running; it can be re-run when it completes"
        ));
    }
    let mut verdicts = vec![];
    let mut infra = vec![];
    let mut failed_total = 0;
    for j in jobs.iter().filter(|j| {
        matches!(
            j["conclusion"].as_str(),
            Some("failure" | "cancelled" | "timed_out")
        )
    }) {
        failed_total += 1;
        let jid = j["id"].as_u64().unwrap_or(0);
        let done = j["completed_at"]
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.with_timezone(&chrono::Utc));
        let killed = d.was_killed_by_us(
            j["runner_name"].as_str().unwrap_or(""),
            j["name"].as_str().unwrap_or(""),
            done,
        );
        let f = forge.job_facts(repo, j, killed).await;
        let v = ar_core::classify::classify(&f);
        if v.is_infra() {
            infra.push(jid);
        }
        verdicts.push(
            json!({"job": j["name"], "job_id": jid, "runner": j["runner_name"], "verdict": v}),
        );
    }
    if dry || infra.is_empty() {
        return Ok(
            json!({"run_id": id, "dry_run": dry, "verdicts": verdicts, "rerun": false, "note": if infra.is_empty() { "no infrastructure failures: nothing to re-run" } else { "dry run" }}),
        );
    }
    if !forge.can_rerun() {
        return Err(format!(
            "{} infra failure(s) in run {id}: this forge requeues them itself (nothing to re-run from AutoRunners)",
            infra.len()
        ));
    }
    match ar_core::classify::rerun_plan(&infra, failed_total) {
        ar_core::classify::RerunPlan::WholeRun => {
            forge.rerun_failed(repo, id).await.map_err(e)?;
        }
        ar_core::classify::RerunPlan::Jobs(ids) => {
            for jid in &ids {
                forge.rerun_job(repo, *jid).await.map_err(e)?;
            }
        }
        ar_core::classify::RerunPlan::Nothing => {}
    }
    d.ev(
        "recovery",
        "info",
        None,
        format!(
            "{repo} run {id}: manual infra re-run of {} job(s)",
            infra.len()
        ),
    );
    Ok(json!({"run_id": id, "verdicts": verdicts, "rerun": true}))
}

/// Which pools the user paused survives restarts, reboots and sleep: `supervisor-paused` means every
/// pool, `paused-pools` lists single pools (one id per line).
pub fn paused_pools(d: &crate::daemon::Daemon) -> (bool, std::collections::BTreeSet<String>) {
    let all = d.data.join("supervisor-paused").exists();
    let pools = std::fs::read_to_string(d.data.join("paused-pools"))
        .unwrap_or_default()
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    (all, pools)
}
/// A removed pool must not stay in the paused list: a pool re-added under the same id (a move back) would
/// start paused after the next restart.
fn forget_paused(d: &crate::daemon::Daemon, id: &str) {
    let (_, mut pools) = paused_pools(d);
    if pools.remove(id) {
        let body: Vec<String> = pools.into_iter().collect();
        let _ = std::fs::write(d.data.join("paused-pools"), body.join("\n"));
    }
}
fn remember_paused(d: &crate::daemon::Daemon, pool: Option<&str>, paused: bool) {
    let (all, mut pools) = paused_pools(d);
    match (pool, paused) {
        (None, true) => {
            let _ = std::fs::write(d.data.join("supervisor-paused"), "paused by user");
        }
        (None, false) => {
            let _ = std::fs::remove_file(d.data.join("supervisor-paused"));
            pools.clear();
        }
        (Some(id), true) => {
            pools.insert(id.to_string());
        }
        (Some(id), false) => {
            if all {
                let _ = std::fs::remove_file(d.data.join("supervisor-paused"));
                pools = d.cfg.read().pools.iter().map(|p| p.id.clone()).collect();
            }
            pools.remove(id);
        }
    }
    let body: Vec<String> = pools.into_iter().collect();
    let _ = std::fs::write(d.data.join("paused-pools"), body.join("\n"));
}

#[cfg(test)]
mod tests {
    /// Operation names that have a match arm in `execute`.
    fn dispatch_arms() -> std::collections::BTreeSet<String> {
        let src = include_str!("exec.rs").replace(
            "
", "
",
        );
        let start = src.find("pub async fn execute").unwrap();
        let body = &src[start..];
        let end = body.find("\n}\n").unwrap();
        let mut out = std::collections::BTreeSet::new();
        for line in body[..end].lines() {
            // arms of the top-level `match op` sit at exactly 8 spaces
            if !line.starts_with("        \"") || !line.contains("=>") {
                continue;
            }
            let head = line.split("=>").next().unwrap();
            for t in head.split('|') {
                out.insert(t.trim().trim_matches('"').to_string());
            }
        }
        out
    }

    #[test]
    fn every_op_has_a_dispatch_arm_and_vice_versa() {
        let arms = dispatch_arms();
        let ops: std::collections::BTreeSet<String> = ar_core::ops::ops()
            .iter()
            .map(|o| o.name.to_string())
            .collect();
        let no_arm: Vec<_> = ops.difference(&arms).collect();
        let no_spec: Vec<_> = arms.difference(&ops).collect();
        assert!(no_arm.is_empty(), "ops without a dispatch arm: {no_arm:?}");
        assert!(no_spec.is_empty(), "arms without an OpSpec: {no_spec:?}");
    }
}
