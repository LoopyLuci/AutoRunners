//! Optional ComputeFabric registration: the daemon declares itself to the local `cfd` as a process service named
//! `autorunners` (`services.create` with `start: false`, so the node never starts a second copy), skips that when the
//! service already exists, and keeps reading the service's state back so `status` can report it.
//!
//! The node runs a service's program only if it is listed in its `worker.programs` (or `worker.exec_allow`); the
//! registration itself does not need that, starting the service does.
use crate::daemon::D;
use ar_core::config::Fabric as FabricCfg;
use ar_core::model::FabricStatus;
use chrono::Utc;
use parking_lot::RwLock;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::sync::Notify;

pub const SERVICE_NAME: &str = "autorunners";

#[derive(Default)]
pub struct Fabric {
    st: RwLock<FabricStatus>,
    /// Poked when the settings change, so the loop acts at once instead of at its next poll.
    pub wake: Notify,
}

/// What the node told us about the service.
#[derive(Debug, PartialEq)]
pub struct Found {
    pub id: String,
    pub state: String,
    pub created: bool,
}

impl Fabric {
    pub fn snapshot(&self, cfg: &FabricCfg) -> FabricStatus {
        let mut s = self.st.read().clone();
        s.enabled = cfg.enabled;
        s.url = cfg.url.clone();
        s.token_file = cfg.token_file.clone();
        if !cfg.enabled {
            s.registered = false;
            s.reachable = false;
        }
        s
    }

    fn record(&self, r: &Result<Found, String>) {
        let now = Utc::now();
        let mut s = self.st.write();
        s.last_checked = Some(now);
        match r {
            Ok(f) => {
                s.registered = true;
                s.reachable = true;
                s.service_id = Some(f.id.clone());
                s.service_state = Some(f.state.clone());
                s.last_ok = Some(now);
                s.last_error = None;
            }
            Err(e) => {
                s.reachable = false;
                s.last_error = Some(e.clone());
            }
        }
    }

    fn reset(&self) {
        *self.st.write() = FabricStatus::default();
    }
}

/// The spec registered with the node. `exe` is this daemon's executable, used when `[fabric] program` is empty.
pub fn build_spec(cfg: &FabricCfg, exe: &str, cfg_path: &str, bind: &str) -> Value {
    let program = if cfg.program.trim().is_empty() {
        exe
    } else {
        cfg.program.trim()
    };
    let mut spec = json!({
        "name": SERVICE_NAME,
        "runtime": {"kind": "process", "program": program, "argv": ["--config", cfg_path]},
        "restart": {"mode": "on_failure"},
    });
    if let Some(port) = bind.rsplit(':').next().and_then(|p| p.parse::<u16>().ok()) {
        spec["ports"] = json!([{"name": "api", "port": port}]);
        spec["health"] = json!({"probe": {"kind": "tcp", "port": port}});
    }
    if !cfg.node.trim().is_empty() {
        spec["placement"] = json!({"node": cfg.node.trim()});
    }
    spec
}

fn token(cfg: &FabricCfg) -> Result<Option<String>, String> {
    if cfg.token_file.trim().is_empty() {
        return Ok(None);
    }
    let t = std::fs::read_to_string(cfg.token_file.trim())
        .map_err(|e| format!("cannot read the token file: {e}"))?;
    let t = t.trim();
    Ok((!t.is_empty()).then(|| t.to_string()))
}

/// One ComputeFabric operation: `GET /api/v1/<op>?k=v` when it only reads, `POST` with a JSON body when it changes
/// state. Returns the `result` of the `{ok, result}` envelope, or the error's message.
async fn call(
    http: &reqwest::Client,
    cfg: &FabricCfg,
    op: &str,
    mutates: bool,
    args: Value,
) -> Result<Value, String> {
    let url = format!("{}/api/v1/{op}", cfg.url.trim().trim_end_matches('/'));
    let mut req = if mutates {
        http.post(&url).json(&args)
    } else {
        http.get(&url).query(&args)
    };
    if let Some(t) = token(cfg)? {
        req = req.bearer_auth(t);
    }
    let resp = req.send().await.map_err(|e| format!("{op}: {e}"))?;
    let code = resp.status();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    if body["ok"] == json!(true) {
        return Ok(body["result"].clone());
    }
    let msg = body["error"]["message"]
        .as_str()
        .map(String::from)
        .unwrap_or_else(|| format!("HTTP {code}"));
    Err(format!("{op}: {msg}"))
}

/// Make sure the node has the `autorunners` service, creating it (stopped) only when it is missing, and return its
/// state. Safe to call as often as you like.
pub async fn sync_once(
    http: &reqwest::Client,
    cfg: &FabricCfg,
    spec: Value,
) -> Result<Found, String> {
    let list = call(http, cfg, "services.list", false, json!({})).await?;
    let existing = list.as_array().and_then(|a| {
        a.iter()
            .find(|s| s["name"] == json!(SERVICE_NAME) && s["deleted"].as_bool() != Some(true))
    });
    let (svc, created) = match existing {
        Some(s) => (s.clone(), false),
        None => (
            call(
                http,
                cfg,
                "services.create",
                true,
                json!({"spec": spec, "start": false}),
            )
            .await?,
            true,
        ),
    };
    Ok(Found {
        id: svc["id"].as_str().unwrap_or_default().to_string(),
        state: svc["state"].as_str().unwrap_or("unknown").to_string(),
        created,
    })
}

/// The daemon's background task. It does nothing while `[fabric] enabled` is false.
pub async fn run(d: D) {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("http client");
    let mut last_error: Option<String> = None;
    loop {
        let (cfg, cfg_path, bind) = {
            let c = d.cfg.read();
            (
                c.fabric.clone(),
                d.cfg_path.display().to_string(),
                c.interfaces.bind.clone(),
            )
        };
        let wait = if !cfg.enabled || !cfg.problems().is_empty() {
            d.fabric.reset();
            last_error = None;
            30
        } else {
            let exe = std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "autorunnersd".into());
            let r = sync_once(&http, &cfg, build_spec(&cfg, &exe, &cfg_path, &bind)).await;
            d.fabric.record(&r);
            match &r {
                Ok(f) => {
                    if f.created {
                        d.ev(
                            "fabric",
                            "info",
                            None,
                            format!(
                                "registered with ComputeFabric as service {} ({})",
                                SERVICE_NAME, f.id
                            ),
                        );
                    }
                    last_error = None;
                    60
                }
                Err(e) => {
                    if last_error.as_deref() != Some(e.as_str()) {
                        d.ev("fabric", "warn", None, format!("ComputeFabric: {e}"));
                    }
                    last_error = Some(e.clone());
                    30
                }
            }
        };
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
            _ = d.fabric.wake.notified() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::{Query, State},
        http::HeaderMap,
        routing::{get, post},
        Json, Router,
    };
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Fake {
        services: Vec<Value>,
        creates: u32,
        tokens: Vec<Option<String>>,
        lists: u32,
    }
    type Shared = Arc<Mutex<Fake>>;

    fn bearer(h: &HeaderMap) -> Option<String> {
        h.get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(String::from)
    }

    /// A stand-in for cfd: the `{ok, result}` envelope, `services.list` and `services.create`, and a 401 for a wrong token.
    async fn fake(want_token: Option<&str>) -> (String, Shared) {
        let shared: Shared = Arc::default();
        let want = want_token.map(String::from);
        let w1 = want.clone();
        let app = Router::new()
            .route(
                "/api/v1/services.list",
                get(
                    move |State(s): State<Shared>, h: HeaderMap, Query(_q): Query<HashMap<String, String>>| {
                        let want = w1.clone();
                        async move {
                            let t = bearer(&h);
                            s.lock().unwrap().tokens.push(t.clone());
                            if want.is_some() && t != want {
                                return (
                                    axum::http::StatusCode::UNAUTHORIZED,
                                    Json(json!({"ok": false, "error": {"code": "unauthorized", "message": "bad token"}})),
                                );
                            }
                            let mut f = s.lock().unwrap();
                            f.lists += 1;
                            (
                                axum::http::StatusCode::OK,
                                Json(json!({"ok": true, "result": f.services})),
                            )
                        }
                    },
                ),
            )
            .route(
                "/api/v1/services.create",
                post(move |State(s): State<Shared>, Json(b): Json<Value>| async move {
                    let mut f = s.lock().unwrap();
                    f.creates += 1;
                    assert_eq!(b["start"], json!(false));
                    let rec = json!({"id": "svc-1", "name": b["spec"]["name"], "spec": b["spec"], "state": "stopped", "desired": "stopped"});
                    f.services.push(rec.clone());
                    Json(json!({"ok": true, "result": rec}))
                }),
            )
            .with_state(shared.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (url, shared)
    }

    fn cfg(url: &str) -> FabricCfg {
        FabricCfg {
            enabled: true,
            url: url.into(),
            ..Default::default()
        }
    }

    #[test]
    fn the_spec_is_a_stopped_on_failure_process_with_a_tcp_probe() {
        let mut c = cfg("http://x");
        c.node = "beta".into();
        let s = build_spec(
            &c,
            "C:/ar/autorunnersd.exe",
            "C:/ar/a.toml",
            "127.0.0.1:47800",
        );
        assert_eq!(s["name"], "autorunners");
        assert_eq!(s["runtime"]["kind"], "process");
        assert_eq!(s["runtime"]["program"], "C:/ar/autorunnersd.exe");
        assert_eq!(s["runtime"]["argv"], json!(["--config", "C:/ar/a.toml"]));
        assert_eq!(s["restart"]["mode"], "on_failure");
        assert_eq!(s["health"]["probe"], json!({"kind": "tcp", "port": 47800}));
        assert_eq!(s["placement"]["node"], "beta");
        c.program = "/usr/bin/ard".into();
        assert_eq!(
            build_spec(&c, "x", "y", "bad")["runtime"]["program"],
            "/usr/bin/ard"
        );
        assert!(build_spec(&c, "x", "y", "bad").get("health").is_none());
    }

    #[tokio::test]
    async fn registers_once_and_skips_when_it_exists() {
        let (url, shared) = fake(None).await;
        let http = reqwest::Client::new();
        let c = cfg(&url);
        let spec = build_spec(&c, "ard", "a.toml", "127.0.0.1:47800");
        let a = sync_once(&http, &c, spec.clone()).await.unwrap();
        assert_eq!(
            a,
            Found {
                id: "svc-1".into(),
                state: "stopped".into(),
                created: true
            }
        );
        let b = sync_once(&http, &c, spec).await.unwrap();
        assert!(!b.created, "the second call finds it and does not create");
        assert_eq!(shared.lock().unwrap().creates, 1);
    }

    #[tokio::test]
    async fn a_deleted_service_is_recreated() {
        let (url, shared) = fake(None).await;
        shared
            .lock()
            .unwrap()
            .services
            .push(json!({"id": "old", "name": "autorunners", "state": "stopped", "deleted": true}));
        let c = cfg(&url);
        let f = sync_once(&reqwest::Client::new(), &c, build_spec(&c, "a", "b", "x:1"))
            .await
            .unwrap();
        assert!(f.created);
    }

    #[tokio::test]
    async fn the_token_file_is_sent_and_a_wrong_token_is_reported() {
        let (url, shared) = fake(Some("sekret")).await;
        let dir = tempfile::tempdir().unwrap();
        let tf = dir.path().join("t");
        std::fs::write(&tf, "sekret\n").unwrap();
        let mut c = cfg(&url);
        c.token_file = tf.display().to_string();
        let http = reqwest::Client::new();
        sync_once(&http, &c, build_spec(&c, "a", "b", "x:1"))
            .await
            .unwrap();
        assert_eq!(shared.lock().unwrap().tokens[0].as_deref(), Some("sekret"));
        std::fs::write(&tf, "wrong").unwrap();
        let e = sync_once(&http, &c, build_spec(&c, "a", "b", "x:1"))
            .await
            .unwrap_err();
        assert!(e.contains("bad token"), "{e}");
        c.token_file = dir.path().join("missing").display().to_string();
        let e = sync_once(&http, &c, build_spec(&c, "a", "b", "x:1"))
            .await
            .unwrap_err();
        assert!(e.contains("token file"), "{e}");
    }

    #[tokio::test]
    async fn an_unreachable_node_is_an_error_and_status_records_it() {
        let c = cfg("http://127.0.0.1:1");
        let r = sync_once(&reqwest::Client::new(), &c, json!({})).await;
        assert!(r.is_err());
        let f = Fabric::default();
        f.record(&r);
        let s = f.snapshot(&c);
        assert!(s.enabled && !s.registered && !s.reachable);
        assert!(s.last_error.is_some() && s.last_checked.is_some());
        f.record(&Ok(Found {
            id: "svc-1".into(),
            state: "running".into(),
            created: false,
        }));
        let s = f.snapshot(&c);
        assert!(s.registered && s.reachable);
        assert_eq!(s.service_state.as_deref(), Some("running"));
        assert!(s.last_error.is_none());
        let off = FabricCfg::default();
        let s = f.snapshot(&off);
        assert!(
            !s.enabled && !s.registered,
            "off means not registered, whatever was seen before"
        );
    }

    #[test]
    fn config_validation_wants_a_url_only_when_enabled() {
        assert!(FabricCfg::default().problems().is_empty());
        let bad = FabricCfg {
            enabled: true,
            ..Default::default()
        };
        assert_eq!(bad.problems().len(), 1);
        assert!(cfg("http://127.0.0.1:7878").problems().is_empty());
    }
}
