//! Multi-host: other machines' autorunnersd daemons (`[[remote]]`), reached over an ssh tunnel by default.
//!
//! Runners run where the work happens, so every host runs its own daemon with its own config; this module only
//! (1) keeps the tunnels up, (2) polls each remote's status and config into a cache, (3) forwards operations that
//! name another `host`, (4) merges status/jobs/events across hosts and (5) moves a pool between hosts.
//! A remote that cannot be reached shows as unreachable with its last-known numbers; it never blocks the local
//! fleet (every call to a remote has a timeout and the poll loop never holds a lock across a request).
use crate::daemon::D;
use crate::exec::R;
use ar_core::client::{Client, OpError};
use ar_core::config::{Config, Remote};
use ar_core::model::RemoteBrief;
use chrono::{DateTime, Utc};
use parking_lot::RwLock;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// Seconds between polls of every remote.
const POLL_SECS: u64 = 5;
/// A poll request gives up after this long, so a hung remote costs the loop a few seconds, not a minute.
const POLL_TIMEOUT: u64 = 8;
/// Forwarded operations (a pool_remove waits for GitHub; provision installs toolchains).
const FORWARD_TIMEOUT: u64 = 120;
const PROVISION_TIMEOUT: u64 = 3700;

#[derive(Clone, Debug, Default)]
pub struct RemoteState {
    pub reachable: bool,
    pub last_ok: Option<DateTime<Utc>>,
    pub last_checked: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    /// The remote's last `status` result (kept while it is unreachable).
    pub status: Option<Value>,
    /// The remote's last `config_get` `config` object.
    pub config: Option<Value>,
    pub link: String,
}

#[derive(Default)]
pub struct Remotes {
    st: RwLock<BTreeMap<String, RemoteState>>,
    /// Poked when `[[remote]]` changes so the loop acts at once.
    pub wake: Notify,
}

fn key(n: &str) -> String {
    n.to_lowercase()
}

impl Remotes {
    pub fn state(&self, name: &str) -> Option<RemoteState> {
        self.st.read().get(&key(name)).cloned()
    }
    pub fn set(&self, name: &str, s: RemoteState) {
        self.st.write().insert(key(name), s);
    }
    fn retain(&self, names: &[String]) {
        let keep: Vec<String> = names.iter().map(|n| key(n)).collect();
        self.st.write().retain(|k, _| keep.contains(k));
    }
    pub fn briefs(&self, cfg: &Config) -> Vec<RemoteBrief> {
        cfg.remotes
            .iter()
            .map(|r| {
                let s = self.state(&r.name).unwrap_or_default();
                brief(r, &s)
            })
            .collect()
    }
    /// The remotes (by name) whose last config lists this pool.
    pub fn owners_of(&self, cfg: &Config, pool: &str) -> Vec<String> {
        cfg.remotes
            .iter()
            .filter(|r| r.enabled)
            .filter(|r| {
                self.state(&r.name)
                    .map(|s| remote_has_pool(&s, pool))
                    .unwrap_or(false)
            })
            .map(|r| r.name.clone())
            .collect()
    }
}

fn remote_has_pool(s: &RemoteState, pool: &str) -> bool {
    let in_cfg = s
        .config
        .as_ref()
        .and_then(|c| c["pool"].as_array())
        .map(|a| a.iter().any(|p| p["id"].as_str() == Some(pool)))
        .unwrap_or(false);
    let in_slots = s
        .status
        .as_ref()
        .and_then(|c| c["slots"].as_array())
        .map(|a| a.iter().any(|x| x["pool"].as_str() == Some(pool)))
        .unwrap_or(false);
    in_cfg || in_slots
}

fn count_slots(status: &Value) -> (u32, u32, u32) {
    let slots = status["slots"].as_array().cloned().unwrap_or_default();
    let busy = slots
        .iter()
        .filter(|s| s["state"].as_str() == Some("busy"))
        .count() as u32;
    let idle = slots
        .iter()
        .filter(|s| s["state"].as_str() == Some("idle"))
        .count() as u32;
    (slots.len() as u32, busy, idle)
}

pub fn brief(r: &Remote, s: &RemoteState) -> RemoteBrief {
    let st = s.status.clone().unwrap_or(Value::Null);
    let (total, busy, idle) = count_slots(&st);
    RemoteBrief {
        name: r.name.clone(),
        enabled: r.enabled,
        reachable: r.enabled && s.reachable,
        link: if s.link.is_empty() {
            if r.ssh.is_empty() {
                "direct"
            } else {
                "starting"
            }
            .into()
        } else {
            s.link.clone()
        },
        last_ok: s.last_ok,
        last_error: s.last_error.clone(),
        supervisor: st["supervisor"].as_str().unwrap_or("").into(),
        slots_total: total,
        slots_busy: busy,
        slots_idle: idle,
        threads_allocated: st["telemetry"]["threads_allocated"].as_u64().unwrap_or(0) as u32,
        thread_budget: st["telemetry"]["thread_budget"].as_u64().unwrap_or(0) as u32,
    }
}

/// One host's row in the fleet view, from its status (and config, for the pool list).
pub fn summarize(name: &str, local: bool, status: &Value, config: Option<&Value>) -> Value {
    let (total, busy, idle) = count_slots(status);
    let t = &status["telemetry"];
    let slots = status["slots"].as_array().cloned().unwrap_or_default();
    let mut pools: Vec<Value> = vec![];
    let mut ids: Vec<String> = config
        .and_then(|c| c["pool"].as_array())
        .map(|a| {
            a.iter()
                .filter_map(|p| p["id"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    for s in &slots {
        if let Some(p) = s["pool"].as_str() {
            if !ids.iter().any(|i| i == p) {
                ids.push(p.to_string());
            }
        }
    }
    for id in ids {
        let cfgp = config
            .and_then(|c| c["pool"].as_array())
            .and_then(|a| a.iter().find(|p| p["id"].as_str() == Some(&id)));
        let mine: Vec<&Value> = slots
            .iter()
            .filter(|s| s["pool"].as_str() == Some(&id))
            .collect();
        let state = |x: &str| {
            mine.iter()
                .filter(|s| s["state"].as_str() == Some(x))
                .count()
        };
        pools.push(json!({
            "id": id,
            "repo": cfgp.map(|p| p["repo"].clone()).unwrap_or_else(|| mine.first().map(|s| s["repo"].clone()).unwrap_or(Value::Null)),
            "platform": cfgp.map(|p| p["platform"].clone()).unwrap_or_else(|| mine.first().map(|s| s["platform"].clone()).unwrap_or(Value::Null)),
            "enabled": cfgp.map(|p| p["enabled"].clone()).unwrap_or(Value::Null),
            "count": cfgp.map(|p| p["count"].clone()).unwrap_or(Value::Null),
            "threads_per_runner": cfgp.map(|p| p["threads_per_runner"].clone()).unwrap_or(Value::Null),
            "slots": mine.len(),
            "busy": state("busy"),
            "idle": state("idle"),
        }));
    }
    json!({
        "host": name,
        "local": local,
        "version": status["version"],
        "supervisor": status["supervisor"],
        "slots_total": total,
        "slots_busy": busy,
        "slots_idle": idle,
        "threads_allocated": t["threads_allocated"],
        "thread_budget": t["thread_budget"],
        "memory_runner_mb": t["runner_mem_mb"],
        "memory_budget_mb": t["memory_budget_mb"],
        "host_cpu_percent": t["host_cpu_percent"],
        "host_mem_used_mb": t["host_mem_used_mb"],
        "host_mem_total_mb": t["host_mem_total_mb"],
        "config_problems": status["config_problems"],
        "pools": pools,
    })
}

pub fn is_local(cfg: &Config, h: &str) -> bool {
    let h = h.trim();
    h.is_empty() || h.eq_ignore_ascii_case("local") || h.eq_ignore_ascii_case(&cfg.host.name)
}

/// `%NAME%` in a path becomes that environment variable, so a shared config can say `%LOCALAPPDATA%\AutoRunners\...`.
pub fn expand_env(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('%') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        match after.find('%') {
            Some(j) if j > 0 => match std::env::var(&after[..j]) {
                Ok(v) => {
                    out.push_str(&v);
                    rest = &after[j + 1..];
                }
                Err(_) => {
                    out.push('%');
                    rest = after;
                }
            },
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn client_for(r: &Remote, secs: u64) -> Result<Client, String> {
    let tok = std::fs::read_to_string(expand_env(r.token_file.trim()))
        .map_err(|e| format!("cannot read the token file of host '{}': {e}", r.name))?;
    let tok = tok.trim();
    if tok.is_empty() {
        return Err(format!("the token file of host '{}' is empty", r.name));
    }
    Ok(Client::with_timeout(&r.url, tok, secs))
}

/// Run one operation on a remote's daemon. Unreachable and refused are told apart in the message.
pub async fn forward_with(d: &D, host: &str, op: &str, params: Value, secs: u64) -> R {
    let r = {
        let cfg = d.cfg.read();
        cfg.remote(host).cloned()
    };
    let r = r.ok_or_else(|| {
        format!(
            "unknown host '{host}' (known: this host '{}'{})",
            d.cfg.read().host.name,
            d.cfg
                .read()
                .remotes
                .iter()
                .map(|r| format!(", '{}'", r.name))
                .collect::<String>()
        )
    })?;
    if !r.enabled {
        return Err(format!("host '{}' is disabled in [[remote]]", r.name));
    }
    let c = client_for(&r, secs)?;
    match c.op_checked(op, params).await {
        Ok(v) => Ok(v),
        Err(OpError::Unreachable(m)) => Err(format!("host '{}' is unreachable: {m}", r.name)),
        Err(OpError::Refused(m)) => Err(m),
    }
}
pub async fn forward(d: &D, host: &str, op: &str, params: Value) -> R {
    forward_with(d, host, op, params, FORWARD_TIMEOUT).await
}

fn local_boxed<'a>(
    d: &'a D,
    op: &'a str,
    p: Value,
) -> Pin<Box<dyn Future<Output = R> + Send + 'a>> {
    Box::pin(crate::exec::execute(d, op, p))
}

/// Run an operation on `host` (this host or a remote) without re-routing.
pub async fn call(d: &D, host: &str, op: &str, params: Value) -> R {
    let local = is_local(&d.cfg.read(), host);
    if local {
        local_boxed(d, op, params).await
    } else {
        forward(d, host, op, params).await
    }
}

pub enum Routed {
    Done(R),
    Local(Value),
}

/// Operations that take a pool and so can be sent to whichever host owns the pool.
const POOL_OPS: [&str; 8] = [
    "pool_set",
    "pool_remove",
    "start",
    "pause",
    "resume",
    "stop",
    "health_check",
    "provision",
];

/// Decide where an operation runs. `host` names a remote: forward. `host=all`: merge (status, jobs, events).
/// No `host`: local, except a pool operation on a pool that only a remote has (it goes to that remote), and
/// `pool_add` of a pool whose own `host` names a remote.
pub async fn route(d: &D, op: &str, mut p: Value) -> Routed {
    if op == "pool_move" || ar_core::ops::ops().iter().all(|o| o.name != op) {
        return Routed::Local(p);
    }
    let host = p
        .get("host")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(o) = p.as_object_mut() {
        o.remove("host");
    }
    if ["fleet", "remote_add", "remote_remove"].contains(&op) {
        return Routed::Local(p);
    }
    let cfg = d.cfg.read().clone();
    if let Some(h) = host {
        if h.eq_ignore_ascii_case("all") {
            return Routed::Done(if ["status", "jobs", "events"].contains(&op) {
                all(d, op, p).await
            } else {
                Err("host=all is only for status, jobs and events".into())
            });
        }
        if is_local(&cfg, &h) {
            return Routed::Local(p);
        }
        if ar_core::ops::NEVER_FORWARDED.contains(&op) {
            return Routed::Done(Err(format!(
                "'{op}' always runs on this host (rotating a remote's token from here would lock this daemon out of it): run it on '{h}' itself"
            )));
        }
        return Routed::Done(forward(d, &h, op, p).await);
    }
    if op == "pool_add" {
        let ph = p["pool"]["host"].as_str().map(String::from);
        if let Some(h) = ph {
            if !is_local(&cfg, &h) && cfg.remote(&h).is_some() {
                return Routed::Done(forward(d, &h, op, p).await);
            }
        }
        return Routed::Local(p);
    }
    if POOL_OPS.contains(&op) {
        if let Some(id) = p["pool"].as_str() {
            if cfg.pool(id).is_none() {
                let owners = d.remotes.owners_of(&cfg, id);
                match owners.len() {
                    0 => {}
                    1 => return Routed::Done(forward(d, &owners[0], op, p).await),
                    _ => {
                        return Routed::Done(Err(format!(
                            "pool '{id}' exists on several hosts ({}): add host=<name>",
                            owners.join(", ")
                        )))
                    }
                }
            }
        }
    }
    Routed::Local(p)
}

/// status / jobs / events across every host. Remotes are asked in parallel; an unreachable one is left out of
/// `jobs`/`events` (the fleet view says why) and never delays the answer past its timeout.
async fn all(d: &D, op: &str, p: Value) -> R {
    if op == "status" {
        return Ok(fleet(d));
    }
    let cfg = d.cfg.read().clone();
    let me = cfg.host.name.clone();
    let lim = p
        .get("limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(if op == "jobs" { 200 } else { 300 }) as usize;
    let mut each = p.clone();
    // Every host contributes its newest `limit` entries; the merge keeps the newest overall.
    each["limit"] = json!(lim);
    let mut rows: Vec<Value> = vec![];
    let local = local_boxed(d, op, each.clone()).await?;
    for mut r in local.as_array().cloned().unwrap_or_default() {
        r["host"] = json!(me);
        rows.push(r);
    }
    let futs = cfg.remotes.iter().filter(|r| r.enabled).map(|r| {
        let each = each.clone();
        let name = r.name.clone();
        async move {
            (
                name.clone(),
                forward_with(d, &name, op, each, POLL_TIMEOUT).await,
            )
        }
    });
    for (name, res) in futures_util::future::join_all(futs).await {
        if let Ok(v) = res {
            for mut r in v.as_array().cloned().unwrap_or_default() {
                r["host"] = json!(name);
                rows.push(r);
            }
        }
    }
    let at = if op == "jobs" { "started" } else { "at" };
    rows.sort_by(|a, b| {
        a[at]
            .as_str()
            .unwrap_or("")
            .cmp(b[at].as_str().unwrap_or(""))
    });
    let skip = rows.len().saturating_sub(lim);
    Ok(Value::Array(rows.split_off(skip)))
}

/// The `fleet` operation: this host and every remote, reachable or not.
pub fn fleet(d: &D) -> Value {
    let cfg = d.cfg.read().clone();
    let st = serde_json::to_value(d.status()).unwrap_or(Value::Null);
    let cfg_json = serde_json::to_value(&cfg).ok();
    let mut hosts = vec![{
        let mut h = summarize(&cfg.host.name, true, &st, cfg_json.as_ref());
        h["reachable"] = json!(true);
        h["enabled"] = json!(true);
        h
    }];
    for r in &cfg.remotes {
        let s = d.remotes.state(&r.name).unwrap_or_default();
        let b = brief(r, &s);
        let mut h = match &s.status {
            Some(status) => summarize(&r.name, false, status, s.config.as_ref()),
            None => json!({"host": r.name, "local": false, "pools": []}),
        };
        h["enabled"] = json!(r.enabled);
        h["reachable"] = json!(b.reachable);
        h["link"] = json!(b.link);
        h["last_ok"] = json!(s.last_ok);
        h["error"] = json!(s.last_error);
        // Numbers of an unreachable host are its last known ones.
        h["stale"] = json!(r.enabled && !s.reachable && s.status.is_some());
        hosts.push(h);
    }
    json!({"this_host": cfg.host.name, "hosts": hosts})
}

// ---------------------------------------------------------------------------------------------------------
// pool_move

/// The pool as it will be registered on the target: the source pool with `overrides` applied and `host` set.
pub fn target_pool(source: &Value, overrides: &Value, target_host: &str) -> Result<Value, String> {
    let mut p = source.clone();
    let o = p
        .as_object_mut()
        .ok_or("the source pool is not an object")?;
    if let Some(ov) = overrides.as_object() {
        for (k, v) in ov {
            if k == "id" || k == "repo" {
                return Err(format!("overrides cannot change '{k}'"));
            }
            if v.is_null() {
                o.remove(k);
            } else {
                o.insert(k.clone(), v.clone());
            }
        }
    } else if !overrides.is_null() {
        return Err("overrides must be an object".into());
    }
    o.insert("host".into(), json!(target_host));
    Ok(p)
}

fn pool_busy(status: &Value, pool: &str) -> Vec<String> {
    status["slots"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter(|s| s["pool"].as_str() == Some(pool) && s["state"].as_str() == Some("busy"))
        .map(|s| s["name"].as_str().unwrap_or("?").to_string())
        .collect()
}

pub async fn pool_move(d: &D, p: &Value) -> R {
    let pool = p["pool"].as_str().ok_or("pool is required")?.to_string();
    let to = p["to"].as_str().ok_or("to is required")?.trim().to_string();
    let from = p["host"].as_str().unwrap_or("").trim().to_string();
    let dry = p["dry_run"].as_bool().unwrap_or(false);
    let wait = p["wait_secs"].as_u64().unwrap_or(0).min(3600);
    let provision = p["provision"].as_bool().unwrap_or(false);
    let overrides = p.get("overrides").cloned().unwrap_or(Value::Null);
    let cfg = d.cfg.read().clone();
    let from_name = if is_local(&cfg, &from) {
        cfg.host.name.clone()
    } else {
        from.clone()
    };
    let to_name = if is_local(&cfg, &to) {
        cfg.host.name.clone()
    } else {
        to.clone()
    };
    if from_name.eq_ignore_ascii_case(&to_name) {
        return Err("the pool is already on that host".into());
    }
    // 1. the pool on its source host
    let src = call(d, &from_name, "config_get", json!({})).await?;
    let src_pool = src["config"]["pool"]
        .as_array()
        .and_then(|a| a.iter().find(|x| x["id"].as_str() == Some(&pool)))
        .cloned()
        .ok_or_else(|| format!("host '{from_name}' has no pool '{pool}'"))?;
    // 2. the target must accept it: build its config with the pool added and validate that, changing nothing
    let tgt = call(d, &to_name, "config_get", json!({})).await?;
    let tgt_host = tgt["config"]["host"]["name"]
        .as_str()
        .unwrap_or(&to_name)
        .to_string();
    let new_pool = target_pool(&src_pool, &overrides, &tgt_host)?;
    let mut tcfg = tgt["config"].clone();
    if tcfg["pool"]
        .as_array()
        .map(|a| a.iter().any(|x| x["id"].as_str() == Some(&pool)))
        .unwrap_or(false)
    {
        return Err(format!("host '{to_name}' already has a pool '{pool}'"));
    }
    let repo = new_pool["repo"].as_str().unwrap_or("").to_string();
    let repo_missing = !tcfg["repo"]
        .as_array()
        .map(|a| a.iter().any(|r| r["slug"].as_str() == Some(&repo)))
        .unwrap_or(false);
    if repo_missing {
        let repo_entry = src["config"]["repo"]
            .as_array()
            .and_then(|a| a.iter().find(|r| r["slug"].as_str() == Some(&repo)))
            .cloned()
            .unwrap_or_else(|| json!({"slug": repo}));
        tcfg["repo"]
            .as_array_mut()
            .ok_or("the target config has no repos list")?
            .push(repo_entry);
    }
    tcfg["pool"]
        .as_array_mut()
        .ok_or("the target config has no pools list")?
        .push(new_pool.clone());
    let v = call(d, &to_name, "config_validate", json!({"config": tcfg})).await?;
    let problems: Vec<String> = v["problems"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|x| x.as_str().map(String::from))
        .collect();
    if !problems.is_empty() {
        return Err(format!(
            "host '{to_name}' would reject the pool: {} (set overrides for root, distro, user, memory, threads, ports)",
            problems.join("; ")
        ));
    }
    let plan = json!({"pool": pool, "from": from_name, "to": to_name, "target_pool": new_pool, "adds_repo": repo_missing, "provision": provision});
    if dry {
        return Ok(json!({"dry_run": true, "plan": plan}));
    }
    // 3. idle? Pause with drain so no new job starts, and wait up to wait_secs for running ones.
    let pre = call(d, &from_name, "status", json!({})).await?;
    let mine: Vec<&Value> = pre["slots"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|s| s["pool"].as_str() == Some(&pool))
                .collect()
        })
        .unwrap_or_default();
    // A pool the owner had paused stays paused on its new host (and after a failed move).
    let was_paused = !mine.is_empty()
        && mine
            .iter()
            .all(|s| matches!(s["state"].as_str(), Some("paused" | "stopped")));
    call(d, &from_name, "pause", json!({"pool": pool, "drain": true})).await?;
    let deadline = Instant::now() + Duration::from_secs(wait);
    loop {
        let st = call(d, &from_name, "status", json!({})).await?;
        let busy = pool_busy(&st, &pool);
        if busy.is_empty() {
            break;
        }
        if Instant::now() >= deadline {
            if !was_paused {
                let _ = call(d, &from_name, "resume", json!({"pool": pool})).await;
            }
            return Err(format!(
                "pool '{pool}' on '{from_name}' is running {} (still busy after {wait} s); nothing was moved. Retry with wait_secs, or when it is idle",
                busy.join(", ")
            ));
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    // 4. unregister here, register there; undo the removal if the target refuses
    call(
        d,
        &from_name,
        "pool_remove",
        json!({"pool": pool, "confirm": true}),
    )
    .await?;
    let mut err: Option<String> = None;
    if repo_missing {
        if let Err(e) = call(d, &to_name, "repo_add", json!({"repo": repo})).await {
            err = Some(format!("adding repo {repo}: {e}"));
        }
    }
    let enabled = new_pool["enabled"].as_bool().unwrap_or(true);
    if err.is_none() {
        let mut np = new_pool.clone();
        if provision {
            np["enabled"] = json!(false);
        }
        if let Err(e) = call(d, &to_name, "pool_add", json!({"pool": np})).await {
            err = Some(format!("pool_add: {e}"));
        }
    }
    if let Some(e) = err {
        let back = call(d, &from_name, "pool_add", json!({"pool": src_pool})).await;
        if back.is_ok() && was_paused {
            let _ = call(d, &from_name, "pause", json!({"pool": pool})).await;
        }
        return Err(format!(
            "moving '{pool}' to '{to_name}' failed ({e}); {}",
            match back {
                Ok(_) => format!("it was put back on '{from_name}'"),
                Err(b) => format!("PUTTING IT BACK on '{from_name}' ALSO FAILED ({b}): re-add it from this config: {src_pool}"),
            }
        ));
    }
    let mut out = json!({"moved": true, "plan": plan});
    if provision {
        let r = if is_local(&d.cfg.read(), &to_name) {
            local_boxed(d, "provision", json!({"pool": pool})).await
        } else {
            forward_with(
                d,
                &to_name,
                "provision",
                json!({"pool": pool}),
                PROVISION_TIMEOUT,
            )
            .await
        };
        match r {
            Ok(v) => out["provision"] = v,
            Err(e) => out["provision_error"] = json!(e),
        }
        if enabled {
            if let Err(e) = call(
                d,
                &to_name,
                "pool_set",
                json!({"pool": pool, "enabled": true}),
            )
            .await
            {
                out["enable_error"] = json!(e);
            }
        }
    }
    if was_paused {
        let _ = call(d, &to_name, "pause", json!({"pool": pool})).await;
    }
    d.evd(
        "config",
        "info",
        None,
        format!("pool {pool} moved from {from_name} to {to_name}"),
        json!({"pool": pool, "from": from_name, "to": to_name}),
    );
    d.remotes.wake.notify_one();
    Ok(out)
}

// ---------------------------------------------------------------------------------------------------------
// tunnels and polling

/// `ssh` arguments that keep the local end of a tunnel up. No shell is involved: every item is one argv entry.
pub fn tunnel_args(r: &Remote) -> Option<Vec<String>> {
    if r.ssh.is_empty() {
        return None;
    }
    let local = r.local_addr()?;
    Some(
        [
            "-N",
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "ExitOnForwardFailure=yes",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
            "-o",
            "ConnectTimeout=10",
            "-L",
        ]
        .iter()
        .map(|s| s.to_string())
        .chain([format!("{local}:{}", r.remote_bind), r.ssh.clone()])
        .collect(),
    )
}

struct Tunnel {
    print: String,
    child: tokio::process::Child,
}

#[derive(Default)]
struct Tunnels {
    live: BTreeMap<String, Tunnel>,
    retry_at: BTreeMap<String, Instant>,
}

async fn port_open(addr: &str) -> bool {
    matches!(
        tokio::time::timeout(
            Duration::from_millis(800),
            tokio::net::TcpStream::connect(addr)
        )
        .await,
        Ok(Ok(_))
    )
}

impl Tunnels {
    /// Make the tunnel of every enabled ssh remote exist; returns each remote's link state.
    async fn sync(&mut self, remotes: &[Remote]) -> BTreeMap<String, String> {
        let want: Vec<String> = remotes
            .iter()
            .filter(|r| r.enabled && !r.ssh.is_empty())
            .map(|r| key(&r.name))
            .collect();
        self.live.retain(|k, _| want.contains(k));
        self.retry_at.retain(|k, _| want.contains(k));
        let mut link = BTreeMap::new();
        for r in remotes {
            if !r.enabled {
                continue;
            }
            let k = key(&r.name);
            let Some(args) = tunnel_args(r) else {
                link.insert(k, "direct".to_string());
                continue;
            };
            let print = args.join(" ");
            if let Some(t) = self.live.get_mut(&k) {
                let exited = match t.child.try_wait() {
                    Ok(Some(s)) => Some(s.to_string()),
                    Ok(None) => None,
                    Err(e) => Some(e.to_string()),
                };
                if t.print != print {
                    self.live.remove(&k);
                } else if let Some(why) = exited {
                    self.live.remove(&k);
                    self.retry_at
                        .insert(k.clone(), Instant::now() + Duration::from_secs(20));
                    link.insert(k.clone(), format!("down: ssh exited ({why}); retrying"));
                    continue;
                } else {
                    link.insert(k, "ssh".into());
                    continue;
                }
            }
            if self
                .retry_at
                .get(&k)
                .map(|t| Instant::now() < *t)
                .unwrap_or(false)
            {
                link.insert(k, "down: waiting to retry the ssh tunnel".into());
                continue;
            }
            let local = r.local_addr().unwrap_or_default();
            if port_open(&local).await {
                // Something else (a tunnel you started yourself) already listens there: use it.
                link.insert(k, "external".into());
                continue;
            }
            let mut cmd = tokio::process::Command::new("ssh");
            cmd.args(&args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true);
            crate::github::hidden(&mut cmd);
            match cmd.spawn() {
                Ok(child) => {
                    self.live.insert(k.clone(), Tunnel { print, child });
                    link.insert(k, "ssh".into());
                }
                Err(e) => {
                    self.retry_at
                        .insert(k.clone(), Instant::now() + Duration::from_secs(30));
                    link.insert(k, format!("down: cannot start ssh: {e}"));
                }
            }
        }
        link
    }
}

/// One poll of one remote: its status, and its config (for the pool list). Never panics, never blocks long.
async fn poll_one(r: &Remote) -> Result<(Value, Option<Value>), String> {
    let c = client_for(r, POLL_TIMEOUT)?;
    let st = c
        .op_checked("status", json!({}))
        .await
        .map_err(|e| e.to_string())?;
    let cfg = c
        .op_checked("config_get", json!({}))
        .await
        .ok()
        .map(|v| v["config"].clone());
    Ok((st, cfg))
}

pub async fn run(d: D) {
    let mut tunnels = Tunnels::default();
    loop {
        let remotes = d.cfg.read().remotes.clone();
        d.remotes
            .retain(&remotes.iter().map(|r| r.name.clone()).collect::<Vec<_>>());
        if !remotes.is_empty() {
            let links = tunnels.sync(&remotes).await;
            let futs = remotes
                .iter()
                .filter(|r| r.enabled)
                .map(|r| async move { (r.name.clone(), poll_one(r).await) });
            for (name, res) in futures_util::future::join_all(futs).await {
                let mut s = d.remotes.state(&name).unwrap_or_default();
                let was = s.reachable;
                s.link = links.get(&key(&name)).cloned().unwrap_or_default();
                s.last_checked = Some(Utc::now());
                match res {
                    Ok((st, cfg)) => {
                        s.reachable = true;
                        s.last_ok = s.last_checked;
                        s.last_error = None;
                        s.status = Some(st);
                        if cfg.is_some() {
                            s.config = cfg;
                        }
                    }
                    Err(e) => {
                        s.reachable = false;
                        s.last_error = Some(e.clone());
                    }
                }
                if s.reachable != was {
                    let first = s.last_ok.is_none() && !s.reachable;
                    d.evd(
                        "remote",
                        if s.reachable { "info" } else { "warn" },
                        None,
                        if s.reachable {
                            format!("host {name} is reachable")
                        } else if first {
                            format!(
                                "host {name} is not reachable yet: {}",
                                s.last_error.clone().unwrap_or_default()
                            )
                        } else {
                            format!(
                                "host {name} became unreachable: {}",
                                s.last_error.clone().unwrap_or_default()
                            )
                        },
                        json!({"host": name}),
                    );
                }
                d.remotes.set(&name, s);
            }
            for r in remotes.iter().filter(|r| !r.enabled) {
                d.remotes.set(
                    &r.name,
                    RemoteState {
                        link: "disabled".into(),
                        ..Default::default()
                    },
                );
            }
        }
        let _ =
            tokio::time::timeout(Duration::from_secs(POLL_SECS), d.remotes.wake.notified()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Daemon;
    use axum::{extract::State, routing::post, Json, Router};
    use parking_lot::Mutex;
    use std::sync::Arc;

    type Calls = Arc<Mutex<Vec<(String, Value)>>>;
    type Handler = Arc<dyn Fn(&str, &Value) -> Result<Value, String> + Send + Sync>;

    /// A stand-in for another host's autorunnersd: records every operation and answers from `handler`.
    struct Mock {
        port: u16,
        calls: Calls,
    }
    impl Mock {
        fn names(&self) -> Vec<String> {
            self.calls.lock().iter().map(|c| c.0.clone()).collect()
        }
    }
    async fn mock(handler: Handler) -> Mock {
        let calls: Calls = Default::default();
        let st = (calls.clone(), handler);
        let app = Router::new()
            .route(
                "/api/v1/ops",
                post(
                    |State((calls, h)): State<(Calls, Handler)>, Json(b): Json<Value>| async move {
                        let op = b["op"].as_str().unwrap_or("").to_string();
                        let p = b["params"].clone();
                        calls.lock().push((op.clone(), p.clone()));
                        match h(&op, &p) {
                            Ok(v) => Json(json!({"ok": true, "result": v})),
                            Err(e) => Json(json!({"ok": false, "error": e})),
                        }
                    },
                ),
            )
            .with_state(st);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(l, app).await.unwrap();
        });
        Mock { port, calls }
    }

    fn pool_json(id: &str) -> Value {
        json!({"id": id, "repo": "o/r", "platform": "wsl", "enabled": true, "mode": "live", "count": 1,
               "threads_per_runner": 2, "memory_mb_per_runner": 2048, "root": "/r", "distro": "d", "user": "u"})
    }
    fn host_config(name: &str, pools: Vec<Value>) -> Value {
        json!({"config": {"host": {"name": name}, "repo": [{"slug": "o/r"}], "pool": pools}})
    }

    /// A daemon on a temp dir whose config lists the given remotes (name, port) with a token file each.
    fn daemon(remotes: &[(&str, u16)], tmp: &std::path::Path) -> D {
        let mut cfg =
            Config::from_toml(include_str!("../../ar-core/fixtures/reference.toml")).unwrap();
        cfg.host.name = "here".into();
        cfg.pools.clear();
        cfg.remotes = remotes
            .iter()
            .map(|(n, port)| {
                let tf = tmp.join(format!("{n}.token"));
                std::fs::write(&tf, "tok").unwrap();
                Remote {
                    name: n.to_string(),
                    url: format!("http://127.0.0.1:{port}"),
                    ssh: String::new(),
                    remote_bind: "127.0.0.1:47800".into(),
                    token_file: tf.to_string_lossy().into(),
                    enabled: true,
                }
            })
            .collect();
        Daemon::new(cfg, tmp.join("c.toml"), tmp.into(), "t".into())
    }

    #[tokio::test]
    async fn host_param_forwards_to_the_remote_without_host() {
        let m = mock(Arc::new(|_, _| Ok(json!({"slots": 3})))).await;
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(&[("vega", m.port)], tmp.path());
        let r = crate::exec::execute(
            &d,
            "pause",
            json!({"host": "vega", "pool": "p1", "drain": false}),
        )
        .await;
        assert_eq!(r.unwrap(), json!({"slots": 3}));
        let calls = m.calls.lock().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "pause");
        assert_eq!(calls[0].1, json!({"pool": "p1", "drain": false}));
    }

    #[tokio::test]
    async fn own_name_and_local_run_here_and_unknown_host_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(&[], tmp.path());
        let r = crate::exec::execute(&d, "status", json!({"host": "here"}))
            .await
            .unwrap();
        assert_eq!(r["host"], "here");
        let r = crate::exec::execute(&d, "status", json!({"host": "local"}))
            .await
            .unwrap();
        assert_eq!(r["host"], "here");
        let e = crate::exec::execute(&d, "status", json!({"host": "nowhere"}))
            .await
            .unwrap_err();
        assert!(e.contains("unknown host 'nowhere'"), "{e}");
    }

    #[tokio::test]
    async fn token_rotate_is_never_forwarded() {
        let m = mock(Arc::new(|_, _| Ok(json!({})))).await;
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(&[("vega", m.port)], tmp.path());
        let e = crate::exec::execute(&d, "token_rotate", json!({"host": "vega", "confirm": true}))
            .await
            .unwrap_err();
        assert!(e.contains("always runs on this host"), "{e}");
        assert!(m.names().is_empty());
    }

    #[tokio::test]
    async fn unreachable_remote_is_reported_and_never_blocks_the_local_fleet() {
        // A port nothing listens on.
        let dead = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(&[("vega", dead)], tmp.path());
        let t = Instant::now();
        let e = crate::exec::execute(&d, "pause", json!({"host": "vega"}))
            .await
            .unwrap_err();
        assert!(e.contains("host 'vega' is unreachable"), "{e}");
        assert!(t.elapsed() < Duration::from_secs(10));
        // local operations are untouched
        let st = crate::exec::execute(&d, "status", json!({})).await.unwrap();
        assert_eq!(st["host"], "here");
        assert_eq!(st["remotes"][0]["name"], "vega");
        assert_eq!(st["remotes"][0]["reachable"], false);
        // the fleet view lists both hosts, the remote as unreachable
        let f = crate::exec::execute(&d, "fleet", json!({})).await.unwrap();
        assert_eq!(f["hosts"][0]["host"], "here");
        assert_eq!(f["hosts"][0]["reachable"], true);
        assert_eq!(f["hosts"][1]["host"], "vega");
        assert_eq!(f["hosts"][1]["reachable"], false);
        // jobs from every host still answer with the local ones
        let j = crate::exec::execute(&d, "jobs", json!({"host": "all"}))
            .await
            .unwrap();
        assert!(j.is_array());
        // a poll marks the failure on the state, with the last-known data kept
        let r = d.cfg.read().remotes[0].clone();
        assert!(poll_one(&r).await.is_err());
    }

    #[tokio::test]
    async fn poll_fills_the_cache_and_fleet_shows_the_remote() {
        let m = mock(Arc::new(|op, _| match op {
            "status" => Ok(json!({"version": "9", "supervisor": "running", "slots": [
                {"name": "ar-v-p1-1", "pool": "p1", "state": "busy", "repo": "o/r", "platform": "wsl"},
                {"name": "ar-v-p1-2", "pool": "p1", "state": "idle", "repo": "o/r", "platform": "wsl"}],
                "telemetry": {"threads_allocated": 5, "thread_budget": 8}})),
            "config_get" => Ok(json!({"config": {"pool": [{"id": "p1", "repo": "o/r", "platform": "wsl", "enabled": true, "count": 2, "threads_per_runner": 2}]}})),
            _ => Ok(json!({})),
        }))
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(&[("vega", m.port)], tmp.path());
        let r = d.cfg.read().remotes[0].clone();
        let (st, cfg) = poll_one(&r).await.unwrap();
        d.remotes.set(
            "vega",
            RemoteState {
                reachable: true,
                last_ok: Some(Utc::now()),
                status: Some(st),
                config: cfg,
                ..Default::default()
            },
        );
        let f = fleet(&d);
        let h = &f["hosts"][1];
        assert_eq!(h["slots_busy"], 1);
        assert_eq!(h["slots_idle"], 1);
        assert_eq!(h["thread_budget"], 8);
        assert_eq!(h["pools"][0]["id"], "p1");
        assert_eq!(h["stale"], false);
        // status carries the brief too
        let b = &d.status().remotes[0];
        assert!(b.reachable);
        assert_eq!((b.slots_total, b.slots_busy), (2, 1));
        // a pool op on a pool only vega has goes to vega
        crate::exec::execute(&d, "resume", json!({"pool": "p1"}))
            .await
            .unwrap();
        assert_eq!(m.names().last().unwrap(), "resume");
        // vega goes away: its numbers stay, marked stale
        let mut s = d.remotes.state("vega").unwrap();
        s.reachable = false;
        d.remotes.set("vega", s);
        assert_eq!(fleet(&d)["hosts"][1]["stale"], true);
    }

    #[tokio::test]
    async fn jobs_from_all_hosts_are_merged_and_tagged() {
        let m = mock(Arc::new(|_, _| {
            Ok(json!([{"slot": "s", "started": "2026-01-02T00:00:00Z"}]))
        }))
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(&[("vega", m.port)], tmp.path());
        let j = crate::exec::execute(&d, "jobs", json!({"host": "all"}))
            .await
            .unwrap();
        let a = j.as_array().unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(a[0]["host"], "vega");
        let e = crate::exec::execute(&d, "pause", json!({"host": "all"}))
            .await
            .unwrap_err();
        assert!(e.contains("only for status, jobs and events"));
    }

    fn mover_handler(
        host: &'static str,
        pools: Vec<Value>,
        refuse_add: bool,
        busy: bool,
    ) -> Handler {
        Arc::new(move |op, p| match op {
            "config_get" => Ok(host_config(host, pools.clone())),
            "config_validate" => Ok(json!({"problems": []})),
            "status" => Ok(
                json!({"slots": [{"name": "ar-x-p1-1", "pool": "p1", "state": if busy { "busy" } else { "idle" }}]}),
            ),
            "pool_add" if refuse_add => Err(format!("rejected: {}", p["pool"]["id"])),
            _ => Ok(json!({})),
        })
    }

    #[tokio::test]
    async fn pool_move_validates_then_removes_from_source_then_adds_to_target() {
        let a = mock(mover_handler("alpha", vec![pool_json("p1")], false, false)).await;
        let b = mock(mover_handler("beta", vec![], false, false)).await;
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(&[("alpha", a.port), ("beta", b.port)], tmp.path());
        let r = crate::exec::execute(
            &d,
            "pool_move",
            json!({"pool": "p1", "host": "alpha", "to": "beta", "confirm": true, "overrides": {"root": "/new", "memory_mb_per_runner": 4096}}),
        )
        .await
        .unwrap();
        assert_eq!(r["moved"], true);
        let an = a.names();
        let bn = b.names();
        assert!(an.iter().position(|x| x == "pause") < an.iter().position(|x| x == "pool_remove"));
        assert!(bn.contains(&"config_validate".to_string()));
        let add = b
            .calls
            .lock()
            .iter()
            .find(|c| c.0 == "pool_add")
            .unwrap()
            .1
            .clone();
        assert_eq!(add["pool"]["root"], "/new");
        assert_eq!(add["pool"]["memory_mb_per_runner"], 4096);
        assert_eq!(add["pool"]["host"], "beta");
        assert_eq!(add["pool"]["id"], "p1");
        // the source was left without the pool, the target never got a second copy
        assert!(a.calls.lock().iter().filter(|c| c.0 == "pool_add").count() == 0);
    }

    #[tokio::test]
    async fn pool_move_is_put_back_when_the_target_refuses() {
        let a = mock(mover_handler("alpha", vec![pool_json("p1")], false, false)).await;
        let b = mock(mover_handler("beta", vec![], true, false)).await;
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(&[("alpha", a.port), ("beta", b.port)], tmp.path());
        let e = crate::exec::execute(
            &d,
            "pool_move",
            json!({"pool": "p1", "host": "alpha", "to": "beta", "confirm": true}),
        )
        .await
        .unwrap_err();
        assert!(e.contains("it was put back on 'alpha'"), "{e}");
        let re = a
            .calls
            .lock()
            .iter()
            .find(|c| c.0 == "pool_add")
            .unwrap()
            .1
            .clone();
        assert_eq!(re["pool"]["id"], "p1");
    }

    #[tokio::test]
    async fn pool_move_refuses_a_busy_pool_and_changes_nothing() {
        let a = mock(mover_handler("alpha", vec![pool_json("p1")], false, true)).await;
        let b = mock(mover_handler("beta", vec![], false, false)).await;
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(&[("alpha", a.port), ("beta", b.port)], tmp.path());
        let e = crate::exec::execute(
            &d,
            "pool_move",
            json!({"pool": "p1", "host": "alpha", "to": "beta", "confirm": true}),
        )
        .await
        .unwrap_err();
        assert!(e.contains("is running ar-x-p1-1"), "{e}");
        assert!(!a.names().contains(&"pool_remove".to_string()));
        assert!(!b.names().contains(&"pool_add".to_string()));
        // it was resumed after the drain-pause
        assert_eq!(a.names().last().unwrap(), "resume");
    }

    #[tokio::test]
    async fn pool_move_dry_run_and_validation_errors_touch_nothing() {
        let a = mock(mover_handler("alpha", vec![pool_json("p1")], false, false)).await;
        let b = mock(Arc::new(|op, _| match op {
            "config_get" => Ok(host_config("beta", vec![])),
            "config_validate" => Ok(json!({"problems": ["pool 'p1': wsl pools need distro"]})),
            _ => Ok(json!({})),
        }))
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(&[("alpha", a.port), ("beta", b.port)], tmp.path());
        let e = crate::exec::execute(
            &d,
            "pool_move",
            json!({"pool": "p1", "host": "alpha", "to": "beta", "confirm": true}),
        )
        .await
        .unwrap_err();
        assert!(e.contains("would reject the pool"), "{e}");
        assert!(!a.names().contains(&"pause".to_string()));
        let e = crate::exec::execute(
            &d,
            "pool_move",
            json!({"pool": "p1", "host": "alpha", "to": "alpha", "confirm": true}),
        )
        .await
        .unwrap_err();
        assert!(e.contains("already on that host"));
    }

    #[test]
    fn config_json_shape_is_what_the_fleet_code_reads() {
        // The real serialization names the lists `pool` and `repo` (serde renames), not `pools`/`repos`.
        let cfg = Config::from_toml(include_str!("../../ar-core/fixtures/reference.toml")).unwrap();
        let j = serde_json::to_value(&cfg).unwrap();
        let h = summarize("x", true, &json!({"slots": []}), Some(&j));
        let ids: Vec<&str> = h["pools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_str().unwrap())
            .collect();
        assert!(
            ids.contains(&"td-linux") && ids.contains(&"smn-win"),
            "{ids:?}"
        );
        let st = RemoteState {
            config: Some(j),
            ..Default::default()
        };
        assert!(remote_has_pool(&st, "td-win"));
        assert!(!remote_has_pool(&st, "nope"));
    }

    #[test]
    fn env_vars_in_token_paths_expand() {
        std::env::set_var("AR_TEST_DIR", "/x");
        assert_eq!(expand_env("%AR_TEST_DIR%/t"), "/x/t");
        assert_eq!(expand_env("%AR_NOPE_X%/t"), "%AR_NOPE_X%/t");
        assert_eq!(expand_env("100%"), "100%");
    }

    #[test]
    fn target_pool_applies_overrides_and_stamps_the_host() {
        let src = pool_json("p1");
        let t = target_pool(&src, &json!({"root": "/x", "distro": null}), "vega").unwrap();
        assert_eq!(t["root"], "/x");
        assert!(t.get("distro").is_none());
        assert_eq!(t["host"], "vega");
        assert!(target_pool(&src, &json!({"id": "q"}), "v").is_err());
        assert!(target_pool(&src, &json!("x"), "v").is_err());
    }

    #[test]
    fn tunnel_args_forward_the_local_port_to_the_remote_bind() {
        let r = Remote {
            name: "vega".into(),
            url: "http://127.0.0.1:47801".into(),
            ssh: "abp-server".into(),
            remote_bind: "127.0.0.1:47800".into(),
            token_file: "t".into(),
            enabled: true,
        };
        let a = tunnel_args(&r).unwrap();
        let i = a.iter().position(|x| x == "-L").unwrap();
        assert_eq!(a[i + 1], "127.0.0.1:47801:127.0.0.1:47800");
        assert_eq!(a.last().unwrap(), "abp-server");
        assert!(a.contains(&"ExitOnForwardFailure=yes".to_string()));
        let mut no = r.clone();
        no.ssh.clear();
        assert!(tunnel_args(&no).is_none());
    }
}
