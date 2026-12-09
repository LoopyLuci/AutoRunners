//! Client for the local AutoRunners API, used by the CLI, the MCP stdio server, the Agent Client Protocol
//! agent and the GUI. Every call goes through POST /api/v1/ops, the same dispatcher the daemon uses for REST.
use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use std::path::PathBuf;

pub fn data_dir() -> PathBuf {
    if let Ok(d) = std::env::var("AUTORUNNERS_DATA") {
        return PathBuf::from(d);
    }
    #[cfg(windows)]
    {
        PathBuf::from(
            std::env::var("LOCALAPPDATA")
                .unwrap_or_else(|_| "C:\\Users\\Default\\AppData\\Local".into()),
        )
        .join("AutoRunners")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()))
            .join(".local/share/autorunners")
    }
}
pub fn default_config_path() -> PathBuf {
    if let Ok(p) = std::env::var("AUTORUNNERS_CONFIG") {
        return PathBuf::from(p);
    }
    if let Ok(p) = std::fs::read_to_string(data_dir().join("config-path")) {
        let p = p.trim();
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    PathBuf::from(r"C:\Projects\AutoRunners\config\autorunners.toml")
}
pub fn token_path() -> PathBuf {
    data_dir().join("api-token")
}
pub fn endpoint_path() -> PathBuf {
    data_dir().join("daemon.json")
}

/// Why an operation call failed: the service could not be reached, or it answered with an error.
#[derive(Debug, Clone, PartialEq)]
pub enum OpError {
    Unreachable(String),
    Refused(String),
}
impl std::fmt::Display for OpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpError::Unreachable(m) | OpError::Refused(m) => f.write_str(m),
        }
    }
}

#[derive(Clone)]
pub struct Client {
    pub base: String,
    token: String,
    http: reqwest::Client,
}

impl Client {
    pub fn new(base: &str, token: &str) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
            token: token.to_string(),
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(600))
                .build()
                .unwrap(),
        }
    }
    /// Like [`Client::new`] with a request timeout (the default is ten minutes, far too long for a status poll).
    pub fn with_timeout(base: &str, token: &str, secs: u64) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
            token: token.to_string(),
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(secs))
                .connect_timeout(std::time::Duration::from_secs(secs.min(5)))
                .build()
                .unwrap(),
        }
    }
    /// Reads the endpoint the daemon published and the API token from the data dir.
    pub fn discover() -> Result<Self> {
        let token = std::fs::read_to_string(token_path()).with_context(|| {
            format!(
                "no API token at {} (is the AutoRunners service running?)",
                token_path().display()
            )
        })?;
        let base = std::fs::read_to_string(endpoint_path())
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v["base"].as_str().map(String::from))
            .unwrap_or_else(|| "http://127.0.0.1:47800".into());
        Ok(Self::new(&base, token.trim()))
    }
    pub fn token(&self) -> &str {
        &self.token
    }
    pub async fn op(&self, op: &str, params: Value) -> Result<Value> {
        self.op_checked(op, params)
            .await
            .map_err(|e| anyhow!(e.to_string()))
    }
    /// [`Client::op`] that tells "could not reach the service" from "the service refused".
    pub async fn op_checked(&self, op: &str, params: Value) -> std::result::Result<Value, OpError> {
        let r = self
            .http
            .post(format!("{}/api/v1/ops", self.base))
            .bearer_auth(&self.token)
            .json(&json!({"op": op, "params": params}))
            .send()
            .await
            .map_err(|e| {
                OpError::Unreachable(format!(
                    "AutoRunners service not reachable at {}: {}",
                    self.base,
                    e.without_url()
                ))
            })?;
        let st = r.status();
        let v: Value = r
            .json()
            .await
            .unwrap_or_else(|_| json!({"ok": false, "error": format!("HTTP {st}")}));
        if v["ok"].as_bool() == Some(true) {
            Ok(v["result"].clone())
        } else {
            Err(OpError::Refused(
                v["error"].as_str().unwrap_or("request failed").to_string(),
            ))
        }
    }
    pub async fn get(&self, path: &str) -> Result<Value> {
        let r = self
            .http
            .get(format!("{}{}", self.base, path))
            .bearer_auth(&self.token)
            .send()
            .await?;
        Ok(r.json().await?)
    }
    pub async fn ping(&self) -> bool {
        self.http
            .get(format!("{}/api/v1/ping", self.base))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    }
    /// Server-Sent Events stream (event + telemetry).
    pub async fn stream(&self) -> Result<reqwest::Response> {
        Ok(self
            .http
            .get(format!("{}/api/v1/stream", self.base))
            .bearer_auth(&self.token)
            .timeout(std::time::Duration::from_secs(60 * 60 * 24 * 365))
            .send()
            .await?)
    }
}
