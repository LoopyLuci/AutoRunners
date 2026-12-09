//! Settings persistence and daemon API access for the native GUI.
//! Every call re-discovers endpoint + token like the CLI does, so token
//! rotation needs no GUI restart and the token never enters the UI.
use ar_core::client::{self, Client};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::mpsc::Sender;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    #[default]
    Dark,
    Light,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Settings {
    pub refresh_secs: u64,
    pub auto_refresh: bool,
    pub theme: Theme,
    pub confirm_destructive: bool,
    pub endpoint_override: String,
    pub page: String,
    pub events_kind: String,
    pub jobs_filter: String,
    pub window_size: Option<[f32; 2]>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            refresh_secs: 2,
            auto_refresh: true,
            theme: Theme::Dark,
            confirm_destructive: true,
            endpoint_override: String::new(),
            page: "dashboard".into(),
            events_kind: String::new(),
            jobs_filter: String::new(),
            window_size: None,
        }
    }
}

impl Settings {
    pub fn path() -> PathBuf {
        client::data_dir().join("gui-settings.json")
    }
    pub fn load() -> Self {
        std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
    pub fn save(&self) {
        let path = Self::path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let tmp = path.with_extension("tmp");
            if std::fs::write(&tmp, s).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }
}

pub fn token_present() -> bool {
    std::fs::read_to_string(client::token_path())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
}

pub fn make_client(base_override: &str) -> Result<Client, String> {
    let base = base_override.trim();
    if base.is_empty() {
        client::Client::discover().map_err(|e| e.to_string())
    } else {
        let token = std::fs::read_to_string(client::token_path())
            .map_err(|e| format!("no API token at {} ({e})", client::token_path().display()))?;
        Ok(Client::new(base, token.trim()))
    }
}

#[derive(Default)]
pub struct SecondaryData {
    pub config: Option<Value>,
    pub jobs: Option<Value>,
    pub events: Option<Value>,
    pub interfaces: Option<Value>,
    pub fleet: Option<Value>,
    pub runners: Vec<Value>,
}

pub enum FetchMsg {
    Status(Result<Value, String>),
    Secondary(Box<SecondaryData>),
    OpDone {
        label: String,
        result: Result<Value, String>,
    },
}

fn spawn_blocking<F, Fut>(handle: &tokio::runtime::Handle, tx_edge: Sender<FetchMsg>, f: F)
where
    F: FnOnce(tokio::runtime::Handle, Sender<FetchMsg>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let handle = handle.clone();
    std::thread::spawn(move || {
        handle.block_on(f(handle.clone(), tx_edge));
    });
}

pub fn fetch_status(handle: &tokio::runtime::Handle, tx: Sender<FetchMsg>, base_override: String) {
    spawn_blocking(handle, tx, move |_h, tx| async move {
        let out: Result<Value, String> = (async move {
            let c = make_client(&base_override)?;
            c.op("status", serde_json::json!({}))
                .await
                .map_err(|e| e.to_string())
        })
        .await;
        let _ = tx.send(FetchMsg::Status(out));
    });
}

pub fn fetch_secondary(
    handle: &tokio::runtime::Handle,
    tx: Sender<FetchMsg>,
    base_override: String,
    events_kind: String,
) {
    spawn_blocking(handle, tx, move |_h, tx| async move {
        let mut d = SecondaryData::default();
        if let Ok(c) = make_client(&base_override) {
            d.config = c.op("config_get", serde_json::json!({})).await.ok();
            d.jobs = c.op("jobs", serde_json::json!({"limit": 30})).await.ok();
            let mut p = serde_json::json!({"limit": 60});
            if !events_kind.is_empty() {
                p["kind"] = serde_json::json!(events_kind);
            }
            d.events = c.op("events", p).await.ok();
            d.interfaces = c.op("interfaces", serde_json::json!({})).await.ok();
            d.fleet = c.op("fleet", serde_json::json!({})).await.ok();
            let mut repos: Vec<String> = Vec::new();
            if let Some(pools) = d
                .config
                .as_ref()
                .and_then(|c| c["config"]["pools"].as_array())
            {
                for pool in pools {
                    if let Some(r) = pool["repo"].as_str() {
                        if !repos.iter().any(|x| x == r) {
                            repos.push(r.to_string());
                        }
                    }
                }
            }
            for repo in repos {
                if let Ok(v) = c
                    .op("github_runners", serde_json::json!({"repo": repo}))
                    .await
                {
                    if let Some(arr) = v.as_array() {
                        d.runners.extend(arr.iter().cloned());
                    }
                }
            }
        }
        let _ = tx.send(FetchMsg::Secondary(Box::new(d)));
    });
}

pub fn run_op(
    handle: &tokio::runtime::Handle,
    tx: Sender<FetchMsg>,
    base_override: String,
    label: String,
    op_name: String,
    params: Value,
) {
    spawn_blocking(handle, tx, move |_h, tx| async move {
        let out: Result<Value, String> = (async move {
            let c = make_client(&base_override)?;
            c.op(&op_name, params).await.map_err(|e| e.to_string())
        })
        .await;
        let _ = tx.send(FetchMsg::OpDone { label, result: out });
    });
}

pub fn fmt_mb(mb: f64) -> String {
    if !mb.is_finite() {
        return "…".into();
    }
    if mb >= 1024.0 {
        format!("{:.1} GB", mb / 1024.0)
    } else {
        format!("{} MB", mb.round() as i64)
    }
}

pub fn fmt_time(iso: &str) -> String {
    if iso.is_empty() {
        return "…".into();
    }
    let s = iso.replacen('T', " ", 1);
    let s = s.trim_end_matches('Z');
    match s.find('.') {
        Some(i) => s[..i].to_string(),
        None => s.to_string(),
    }
}

pub fn fmt_dur(secs: Option<f64>) -> String {
    match secs {
        None => "—".into(),
        Some(s) if s >= 60.0 => format!("{:.1} min", s / 60.0),
        Some(s) => format!("{} s", s.round() as i64),
    }
}

pub fn num(v: &Value) -> f64 {
    v.as_f64().unwrap_or(0.0)
}

pub fn txt(v: &Value) -> String {
    v.as_str().unwrap_or("").to_string()
}

/// Label names from either ["self-hosted", ...] or [{"name": ...}, ...] shapes.
pub fn label_names(v: &Value) -> Vec<String> {
    match v.as_array() {
        Some(a) => a
            .iter()
            .filter_map(|x| {
                x.as_str()
                    .map(|s| s.to_string())
                    .or_else(|| x["name"].as_str().map(|s| s.to_string()))
            })
            .collect(),
        None => Vec::new(),
    }
}
