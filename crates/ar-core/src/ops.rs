//! The single operations registry. REST routes, CLI subcommands, MCP tools, A2A skills, both ACPs and the GUI
//! are all generated from (or dispatch into) this list, so every interface has identical behavior.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Serialize, Clone, Debug)]
pub struct OpSpec {
    pub name: &'static str,
    pub title: &'static str,
    pub summary: &'static str,
    /// Needs `confirm: true` (CLI `--yes`) or the call is refused.
    pub destructive: bool,
    pub read_only: bool,
    pub method: &'static str,
    pub path: &'static str,
    pub params: Value,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct OpRequest {
    pub op: String,
    #[serde(default)]
    pub params: Value,
}

fn obj(props: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": props, "required": required, "additionalProperties": false})
}
fn pool_opt() -> Value {
    json!({"type": "string", "description": "Pool id. Omit for every pool."})
}
fn confirm() -> Value {
    json!({"type": "boolean", "description": "Must be true: this action is destructive."})
}

/// Operations that never take a `host`: they are about the fleet itself, or carry their own host parameters.
const NO_HOST_PARAM: [&str; 4] = ["fleet", "remote_add", "remote_remove", "pool_move"];
/// Operations that always run on this host and are never forwarded (rotating a remote's token from here would lock
/// this daemon out of it).
pub const NEVER_FORWARDED: [&str; 1] = ["token_rotate"];

fn host_param() -> Value {
    json!({"type": "string", "description": "Which host runs this: a [[remote]] name, or omit for this host. status, jobs and events also accept \"all\" (every reachable host, results tagged with `host`)."})
}

/// Every operation takes an optional `host`: the dispatcher forwards it to that remote's daemon (docs/MULTI-HOST.md).
pub fn ops() -> Vec<OpSpec> {
    let mut v = base_ops();
    for o in &mut v {
        if NO_HOST_PARAM.contains(&o.name) {
            continue;
        }
        if let Some(props) = o
            .params
            .get_mut("properties")
            .and_then(|p| p.as_object_mut())
        {
            props.insert("host".into(), host_param());
        }
    }
    v
}

fn base_ops() -> Vec<OpSpec> {
    let none = || obj(json!({}), &[]);
    vec![
        OpSpec { name: "status", title: "Status", summary: "Every runner slot's state, health, current job, plus telemetry.", destructive: false, read_only: true, method: "GET", path: "/api/v1/status", params: none() },
        OpSpec { name: "telemetry", title: "Telemetry", summary: "Live CPU, threads and RAM against the budget, WSL VM and sccache hit rates.", destructive: false, read_only: true, method: "GET", path: "/api/v1/telemetry", params: none() },
        OpSpec { name: "config_get", title: "Get config", summary: "The current configuration (repos, pools, budgets, recovery, interfaces).", destructive: false, read_only: true, method: "GET", path: "/api/v1/config", params: none() },
        OpSpec { name: "config_validate", title: "Validate config", summary: "Check a configuration against the thread/RAM budget and all rules without applying it.", destructive: false, read_only: true, method: "POST", path: "/api/v1/config/validate", params: obj(json!({"config": {"type": "object"}}), &["config"]) },
        OpSpec { name: "config_set", title: "Replace config", summary: "Validate and apply a whole configuration. Needs confirm: a replacement can drop repos, pools and limits.", destructive: true, read_only: false, method: "PUT", path: "/api/v1/config", params: obj(json!({"config": {"type": "object"}, "confirm": confirm()}), &["config"]) },
        OpSpec { name: "start", title: "Start", summary: "Start runner slots (all, or one pool). Each slot must pass its health check before it registers.", destructive: false, read_only: false, method: "POST", path: "/api/v1/start", params: obj(json!({"pool": pool_opt()}), &[]) },
        OpSpec { name: "pause", title: "Pause", summary: "Stop taking new jobs. With drain (default) a running job finishes first; otherwise it is stopped and re-run later.", destructive: false, read_only: false, method: "POST", path: "/api/v1/pause", params: obj(json!({"pool": pool_opt(), "drain": {"type": "boolean", "default": true}}), &[]) },
        OpSpec { name: "resume", title: "Resume", summary: "Resume paused or quarantined slots (they are health-checked again first).", destructive: false, read_only: false, method: "POST", path: "/api/v1/resume", params: obj(json!({"pool": pool_opt()}), &[]) },
        OpSpec { name: "stop", title: "Stop now", summary: "Stop slots immediately. Running jobs are killed (and auto re-run as infrastructure failures).", destructive: true, read_only: false, method: "POST", path: "/api/v1/stop", params: obj(json!({"pool": pool_opt(), "confirm": confirm()}), &["confirm"]) },
        OpSpec { name: "health_check", title: "Health check", summary: "Run the health self-test now on one slot, one pool or every slot. full=true also builds a probe crate.", destructive: false, read_only: false, method: "POST", path: "/api/v1/health-check", params: obj(json!({"pool": pool_opt(), "slot": {"type": "string"}, "full": {"type": "boolean", "default": true}}), &[]) },
        OpSpec { name: "pool_set", title: "Change pool", summary: "Change a pool's runner count, guaranteed threads, thread priority and maximum, memory, mode (live/probe), labels or enabled flag. Budget-checked.", destructive: false, read_only: false, method: "PATCH", path: "/api/v1/pools/{pool}", params: obj(json!({"pool": {"type": "string"}, "count": {"type": "integer", "minimum": 0}, "threads_per_runner": {"type": "integer", "minimum": 1, "description": "Guaranteed minimum threads per slot."}, "priority": {"type": "integer", "description": "Dynamic allocation: higher gets a larger share of the threads idle slots lend."}, "max_threads_per_runner": {"type": "integer", "minimum": 0, "description": "Dynamic allocation: most threads a busy slot may hold. 0 = no maximum."}, "memory_mb_per_runner": {"type": "integer", "minimum": 1024}, "mode": {"type": "string", "enum": ["live", "probe"]}, "enabled": {"type": "boolean"}, "labels": {"type": "array", "items": {"type": "string"}}}), &["pool"]) },
        OpSpec { name: "pool_add", title: "Add pool", summary: "Add a pool of runners for a repo (windows or wsl).", destructive: false, read_only: false, method: "POST", path: "/api/v1/pools", params: obj(json!({"pool": {"type": "object"}}), &["pool"]) },
        OpSpec { name: "pool_remove", title: "Remove pool", summary: "Stop a pool, unregister its runners from GitHub and remove it from the config. Slot folders are kept.", destructive: true, read_only: false, method: "DELETE", path: "/api/v1/pools/{pool}", params: obj(json!({"pool": {"type": "string"}, "confirm": confirm()}), &["pool", "confirm"]) },
        OpSpec { name: "repo_add", title: "Add repo", summary: "Add a GitHub repo (owner/name). Add a pool for it to get runners.", destructive: false, read_only: false, method: "POST", path: "/api/v1/repos", params: obj(json!({"repo": {"type": "string"}, "enabled": {"type": "boolean", "default": true}}), &["repo"]) },
        OpSpec { name: "repo_remove", title: "Remove repo", summary: "Remove a repo and all its pools; unregisters their runners from GitHub.", destructive: true, read_only: false, method: "DELETE", path: "/api/v1/repos/{repo}", params: obj(json!({"repo": {"type": "string"}, "confirm": confirm()}), &["repo", "confirm"]) },
        OpSpec { name: "github_runners", title: "GitHub registrations", summary: "List the self-hosted runner registrations GitHub has for a repo.", destructive: false, read_only: true, method: "GET", path: "/api/v1/github/runners", params: obj(json!({"repo": {"type": "string"}}), &["repo"]) },
        OpSpec { name: "unregister_stale", title: "Unregister stale runners", summary: "Delete offline registrations on GitHub: AutoRunners' own (ar-*) and the names listed in also.", destructive: true, read_only: false, method: "POST", path: "/api/v1/github/unregister-stale", params: obj(json!({"repo": {"type": "string"}, "also": {"type": "array", "items": {"type": "string"}}, "confirm": confirm()}), &["repo", "confirm"]) },
        OpSpec { name: "jobs", title: "Job history", summary: "Jobs AutoRunners slots ran: durations, results, verdicts and re-runs.", destructive: false, read_only: true, method: "GET", path: "/api/v1/jobs", params: obj(json!({"limit": {"type": "integer", "default": 200}, "slot": {"type": "string"}, "repo": {"type": "string"}}), &[]) },
        OpSpec { name: "events", title: "Events", summary: "Supervisor events: lifecycle, health, jobs, recovery, power (sleep/wake), config.", destructive: false, read_only: true, method: "GET", path: "/api/v1/events", params: obj(json!({"since": {"type": "integer"}, "kind": {"type": "string"}, "limit": {"type": "integer", "default": 300}}), &[]) },
        OpSpec { name: "logs", title: "Logs", summary: "Search the daemon log or a slot's runner log.", destructive: false, read_only: true, method: "GET", path: "/api/v1/logs", params: obj(json!({"source": {"type": "string", "default": "daemon"}, "query": {"type": "string"}, "level": {"type": "string"}, "limit": {"type": "integer", "default": 500}}), &[]) },
        OpSpec { name: "log_sources", title: "Log sources", summary: "The logs that can be read.", destructive: false, read_only: true, method: "GET", path: "/api/v1/logs/sources", params: none() },
        OpSpec { name: "recovery_scan", title: "Scan for infra failures", summary: "Look at recent failed jobs on AutoRunners runners now and re-run the ones that failed for infrastructure reasons.", destructive: false, read_only: false, method: "POST", path: "/api/v1/recovery/scan", params: none() },
        OpSpec { name: "rerun_infra", title: "Re-run infra failures", summary: "Re-run the failed jobs of one run if (and only if) they failed for infrastructure reasons. dry_run shows the verdicts.", destructive: false, read_only: false, method: "POST", path: "/api/v1/recovery/rerun", params: obj(json!({"repo": {"type": "string"}, "run_id": {"type": "integer"}, "dry_run": {"type": "boolean", "default": false}}), &["repo", "run_id"]) },
        OpSpec { name: "simulate_suspend", title: "Simulate sleep", summary: "Run the exact handler Windows calls before sleep (slots stop, running jobs noted for re-run).", destructive: false, read_only: false, method: "POST", path: "/api/v1/power/suspend", params: none() },
        OpSpec { name: "simulate_resume", title: "Simulate wake", summary: "Run the exact handler Windows calls after wake (slots re-checked and restarted).", destructive: false, read_only: false, method: "POST", path: "/api/v1/power/resume", params: obj(json!({"reason": {"type": "string"}}), &[]) },
        OpSpec { name: "interfaces", title: "Interfaces", summary: "Status of every interface: REST, SSE, CLI, MCP (stdio/HTTP), A2A, Agent Communication Protocol, Agent Client Protocol.", destructive: false, read_only: true, method: "GET", path: "/api/v1/interfaces", params: none() },
        OpSpec { name: "interfaces_set", title: "Change interfaces", summary: "Turn HTTP interfaces on or off (REST stays on for the GUI unless rest=false and confirm).", destructive: false, read_only: false, method: "PATCH", path: "/api/v1/interfaces", params: obj(json!({"mcp_http": {"type": "boolean"}, "a2a": {"type": "boolean"}, "acp_comm": {"type": "boolean"}, "rest": {"type": "boolean"}, "confirm": confirm()}), &[]) },
        OpSpec { name: "allocation", title: "Thread allocation", summary: "The thread allocation mode (dynamic or static) and what every slot holds now against its guaranteed minimum.", destructive: false, read_only: true, method: "GET", path: "/api/v1/allocation", params: none() },
        OpSpec { name: "allocation_set", title: "Change thread allocation", summary: "Switch between dynamic allocation (idle slots lend their threads to busy ones, minimums guaranteed) and static (every slot keeps its own CPUs); set the rebalance interval. Idle slots restart to switch.", destructive: false, read_only: false, method: "PATCH", path: "/api/v1/allocation", params: obj(json!({"mode": {"type": "string", "enum": ["dynamic", "static"]}, "tick_secs": {"type": "integer", "minimum": 1, "maximum": 3600}}), &[]) },
        OpSpec { name: "fabric", title: "ComputeFabric", summary: "Whether AutoRunners is registered with the local ComputeFabric node as the `autorunners` service, and that service's state.", destructive: false, read_only: true, method: "GET", path: "/api/v1/fabric", params: none() },
        OpSpec { name: "fabric_set", title: "Change ComputeFabric", summary: "Turn the optional ComputeFabric registration on or off and set the node's url, the token file, the node to pin to and the program to register.", destructive: false, read_only: false, method: "PATCH", path: "/api/v1/fabric", params: obj(json!({"enabled": {"type": "boolean"}, "url": {"type": "string"}, "token_file": {"type": "string"}, "node": {"type": "string"}, "program": {"type": "string"}}), &[]) },
        OpSpec { name: "fleet", title: "Fleet", summary: "Every host AutoRunners knows (this one and each [[remote]]): reachable or not, supervisor state, slots busy/idle, threads and memory against each host's budget, pools.", destructive: false, read_only: true, method: "GET", path: "/api/v1/fleet", params: none() },
        OpSpec { name: "remote_add", title: "Add remote host", summary: "Add another host's autorunnersd to this fleet (reached over an ssh tunnel by default). The remote's own config and token stay on that host.", destructive: false, read_only: false, method: "POST", path: "/api/v1/remotes", params: obj(json!({"name": {"type": "string"}, "url": {"type": "string", "description": "Local end, such as http://127.0.0.1:47801"}, "ssh": {"type": "string", "description": "ssh host alias; the daemon keeps the tunnel up"}, "remote_bind": {"type": "string", "default": "127.0.0.1:47800"}, "token_file": {"type": "string"}, "enabled": {"type": "boolean", "default": true}}), &["name", "url", "token_file"]) },
        OpSpec { name: "remote_remove", title: "Remove remote host", summary: "Forget a remote host (its runners keep running there; only this daemon stops watching it).", destructive: true, read_only: false, method: "DELETE", path: "/api/v1/remotes", params: obj(json!({"name": {"type": "string"}, "confirm": confirm()}), &["name", "confirm"]) },
        OpSpec { name: "pool_move", title: "Move pool to another host", summary: "Move a pool from one host to another: checked on the target first, then unregistered from the source and registered on the target (rolled back if the target refuses). Refuses while the pool has a running job unless wait_secs lets it drain. overrides replaces per-host settings such as root, distro, user or memory.", destructive: true, read_only: false, method: "POST", path: "/api/v1/pool-move", params: obj(json!({"pool": {"type": "string"}, "to": {"type": "string", "description": "Target host: a [[remote]] name, or this host's name"}, "host": {"type": "string", "description": "Source host (omit for this host)"}, "overrides": {"type": "object", "description": "Pool fields to replace on the target (root, distro, user, memory_mb_per_runner, threads_per_runner, count, sccache_port, env, ...)"}, "wait_secs": {"type": "integer", "default": 0, "description": "Wait this long for running jobs to finish (the pool is paused with drain meanwhile)"}, "provision": {"type": "boolean", "default": false, "description": "Install the pool's toolchains on the target before enabling it"}, "dry_run": {"type": "boolean", "default": false}, "confirm": confirm()}), &["pool", "to", "confirm"]) },
        OpSpec { name: "token_rotate", title: "Rotate API token", summary: "Issue a new API token; every client must re-read it.", destructive: true, read_only: false, method: "POST", path: "/api/v1/token/rotate", params: obj(json!({"confirm": confirm()}), &["confirm"]) },
        OpSpec { name: "updates_check", title: "Check for updates", summary: "Compare the installed actions/runner and sccache with the latest releases.", destructive: false, read_only: true, method: "GET", path: "/api/v1/updates", params: none() },
        OpSpec { name: "update_runner", title: "Update runner version", summary: "Switch every slot to another actions/runner version (slots drain, then reinstall).", destructive: false, read_only: false, method: "POST", path: "/api/v1/updates/runner", params: obj(json!({"version": {"type": "string"}}), &["version"]) },
        OpSpec { name: "provision", title: "Provision pool", summary: "Install or repair a pool's toolchains (Rust stable/nightly, sccache, runner package, build deps).", destructive: false, read_only: false, method: "POST", path: "/api/v1/provision", params: obj(json!({"pool": {"type": "string"}}), &["pool"]) },
        OpSpec { name: "autostart", title: "Autostart", summary: "Show or (re)install the Windows tasks that start AutoRunners at logon, keep it alive and run the wake handler.", destructive: false, read_only: false, method: "POST", path: "/api/v1/autostart", params: obj(json!({"install": {"type": "boolean"}}), &[]) },
    ]
}

pub fn find(name: &str) -> Option<OpSpec> {
    ops().into_iter().find(|o| o.name == name)
}

/// Refuse destructive ops without confirm=true. Shared by every interface.
pub fn check_confirm(name: &str, params: &Value) -> Result<(), String> {
    let spec = find(name).ok_or_else(|| format!("unknown operation '{name}'"))?;
    if spec.destructive && params.get("confirm").and_then(|v| v.as_bool()) != Some(true) {
        return Err(format!(
            "'{name}' is destructive: repeat it with confirm=true (CLI: --yes)"
        ));
    }
    Ok(())
}

/// OpenAPI 3.1 document generated from the registry.
pub fn openapi(version: &str) -> Value {
    let mut paths = serde_json::Map::new();
    for o in ops() {
        let mut params = vec![];
        if o.path.contains("{pool}") {
            params.push(json!({"name": "pool", "in": "path", "required": true, "schema": {"type": "string"}}));
        }
        if o.path.contains("{repo}") {
            params.push(json!({"name": "repo", "in": "path", "required": true, "description": "owner~name (slash replaced by ~) or URL-encoded owner/name", "schema": {"type": "string"}}));
        }
        let mut op = json!({
            "operationId": o.name, "summary": o.title, "description": o.summary,
            "tags": [if o.read_only {"read"} else if o.destructive {"destructive"} else {"control"}],
            "parameters": params,
            "responses": {"200": {"description": "OK", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Result"}}}},
                          "400": {"description": "Bad request or confirm missing"}, "401": {"description": "Missing or wrong token"}},
            "x-autorunners-destructive": o.destructive,
        });
        if o.method == "GET" {
            if let Some(props) = o.params.get("properties").and_then(|p| p.as_object()) {
                let arr = op["parameters"].as_array_mut().unwrap();
                for (k, v) in props {
                    arr.push(json!({"name": k, "in": "query", "required": false, "schema": v}));
                }
            }
        } else {
            op["requestBody"] =
                json!({"required": false, "content": {"application/json": {"schema": o.params}}});
        }
        let entry = paths.entry(o.path.to_string()).or_insert_with(|| json!({}));
        entry[o.method.to_lowercase()] = op;
    }
    paths.insert("/api/v1/ops".into(), json!({"post": {"operationId": "op", "summary": "Run any operation by name", "requestBody": {"content": {"application/json": {"schema": {"$ref": "#/components/schemas/OpRequest"}}}}, "responses": {"200": {"description": "OK"}}}}));
    paths.insert("/api/v1/stream".into(), json!({"get": {"operationId": "stream", "summary": "Server-Sent Events: `event` (every supervisor event) and `telemetry` (every 2 s)", "responses": {"200": {"description": "text/event-stream"}}}}));
    json!({
        "openapi": "3.1.0",
        "info": {"title": "AutoRunners API", "version": version, "description": "Local control API for AutoRunners. Every operation is also available through the CLI, MCP, A2A and both ACPs."},
        "servers": [{"url": "http://127.0.0.1:47800"}],
        "security": [{"bearer": []}],
        "paths": paths,
        "components": {
            "securitySchemes": {"bearer": {"type": "http", "scheme": "bearer", "description": "Token in %LOCALAPPDATA%\\AutoRunners\\api-token"}},
            "schemas": {
                "OpRequest": {"type": "object", "properties": {"op": {"type": "string", "enum": ops().iter().map(|o| o.name).collect::<Vec<_>>()}, "params": {"type": "object"}}, "required": ["op"]},
                "Result": {"type": "object", "properties": {"ok": {"type": "boolean"}, "result": {}, "error": {"type": "string"}}}
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_unique() {
        let mut n: Vec<_> = ops().iter().map(|o| o.name).collect();
        let l = n.len();
        n.sort();
        n.dedup();
        assert_eq!(l, n.len());
    }
    #[test]
    fn destructive_needs_confirm() {
        assert!(check_confirm("repo_remove", &json!({"repo": "a/b"})).is_err());
        assert!(check_confirm("repo_remove", &json!({"repo": "a/b", "confirm": true})).is_ok());
        assert!(check_confirm("status", &json!({})).is_ok());
        assert!(check_confirm("nope", &json!({})).is_err());
    }
    #[test]
    fn openapi_has_every_op() {
        let d = openapi("t");
        let s = d.to_string();
        for o in ops() {
            assert!(
                s.contains(&format!("\"operationId\":\"{}\"", o.name)),
                "{}",
                o.name
            );
        }
    }
    #[test]
    fn config_set_is_destructive() {
        assert!(check_confirm("config_set", &json!({"config": {}})).is_err());
        assert!(check_confirm("config_set", &json!({"config": {}, "confirm": true})).is_ok());
    }
}
