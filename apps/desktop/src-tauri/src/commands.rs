//! Tauri commands: thin proxies over the AutoRunners operations dispatcher.
//! Every call re-discovers the endpoint + API token exactly like the CLI does
//! (`ar_core::client::Client::discover`), so token rotation needs no GUI restart
//! and the token itself never enters the webview.
use ar_core::client::Client;
use serde_json::{json, Map, Value};

fn client() -> Result<Client, String> {
    Client::discover().map_err(|e| e.to_string())
}

async fn op(name: &str, params: Value) -> Result<Value, String> {
    client()?.op(name, params).await.map_err(|e| e.to_string())
}

/// Build an operation-params object, dropping nulls so optional filters stay unset.
fn params(pairs: Vec<(&str, Value)>) -> Value {
    let mut m = Map::new();
    for (k, v) in pairs {
        if !v.is_null() {
            m.insert(k.to_string(), v);
        }
    }
    Value::Object(m)
}

#[tauri::command]
pub async fn daemon_ping() -> Result<Value, String> {
    match Client::discover() {
        Ok(c) => {
            let ok = c.ping().await;
            Ok(json!({ "ok": ok, "base": c.base }))
        }
        Err(e) => Ok(json!({ "ok": false, "error": e.to_string() })),
    }
}

#[tauri::command]
pub async fn get_status() -> Result<Value, String> {
    op("status", json!({})).await
}

#[tauri::command]
pub async fn get_telemetry() -> Result<Value, String> {
    op("telemetry", json!({})).await
}

#[tauri::command]
pub async fn get_config() -> Result<Value, String> {
    op("config_get", json!({})).await
}

#[tauri::command]
pub async fn get_interfaces() -> Result<Value, String> {
    op("interfaces", json!({})).await
}

#[tauri::command]
pub async fn get_events(kind: Option<String>, limit: Option<u64>) -> Result<Value, String> {
    op(
        "events",
        params(vec![
            ("kind", kind.map(Value::from).unwrap_or(Value::Null)),
            ("limit", limit.map(Value::from).unwrap_or(Value::Null)),
        ]),
    )
    .await
}

#[tauri::command]
pub async fn get_jobs(
    limit: Option<u64>,
    slot: Option<String>,
    repo: Option<String>,
) -> Result<Value, String> {
    op(
        "jobs",
        params(vec![
            ("limit", limit.map(Value::from).unwrap_or(Value::Null)),
            ("slot", slot.map(Value::from).unwrap_or(Value::Null)),
            ("repo", repo.map(Value::from).unwrap_or(Value::Null)),
        ]),
    )
    .await
}

#[tauri::command]
pub async fn get_github_runners(repo: String) -> Result<Value, String> {
    op("github_runners", json!({ "repo": repo })).await
}

#[tauri::command]
pub async fn get_logs(
    source: Option<String>,
    query: Option<String>,
    level: Option<String>,
    limit: Option<u64>,
) -> Result<Value, String> {
    op(
        "logs",
        params(vec![
            ("source", source.map(Value::from).unwrap_or(Value::Null)),
            ("query", query.map(Value::from).unwrap_or(Value::Null)),
            ("level", level.map(Value::from).unwrap_or(Value::Null)),
            ("limit", limit.map(Value::from).unwrap_or(Value::Null)),
        ]),
    )
    .await
}

/// Run any registry operation by name (start, pause, pool_set, rerun_infra, ...).
/// Destructive operations still require `confirm: true` in params — the service enforces it.
#[tauri::command]
pub async fn run_op(op_name: String, params: Option<Value>) -> Result<Value, String> {
    op(&op_name, params.unwrap_or_else(|| json!({}))).await
}
