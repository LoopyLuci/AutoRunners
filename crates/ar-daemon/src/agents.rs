//! Agent protocol endpoints, all dispatching into the same executor as REST:
//! * MCP streamable HTTP at /mcp (rmcp),
//! * A2A 1.0 (JSON-RPC binding) at /a2a, agent card at /.well-known/agent-card.json,
//! * Agent Communication Protocol (BeeAI/IBM REST, acp-sdk 1.0 wire format) under /acp.
use crate::daemon::D;
use crate::http::{auth, gate};
use ar_core::agent::{self, OpRunner, Reply};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::sse::{Event as SseEvent, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::{Arc, OnceLock};

pub fn runner(d: &D) -> OpRunner {
    let d = d.clone();
    Arc::new(move |op: String, p: Value| {
        let d = d.clone();
        Box::pin(async move { crate::exec::execute(&d, &op, p).await })
    })
}

pub fn routes(d: D) -> Router<D> {
    // MCP: rmcp's streamable HTTP service, behind the same bearer token as REST.
    use rmcp::transport::streamable_http_server::{
        session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
    };
    let r = runner(&d);
    let mcp = StreamableHttpService::new(
        move || Ok(ar_core::mcp::AutoRunnersMcp::new(r.clone())),
        LocalSessionManager::default().into(),
        StreamableHttpServerConfig::default(),
    );
    let mcp = Router::new()
        .nest_service("/mcp", mcp)
        .layer(axum::middleware::from_fn_with_state(d.clone(), auth))
        .layer(axum::middleware::from_fn_with_state(
            (d.clone(), "mcp"),
            gate,
        ));

    let a2a = Router::new()
        .route("/a2a", post(a2a_rpc))
        .layer(axum::middleware::from_fn_with_state(d.clone(), auth))
        .layer(axum::middleware::from_fn_with_state(
            (d.clone(), "a2a"),
            gate,
        ));
    let card = Router::new()
        .route("/.well-known/agent-card.json", get(agent_card))
        .layer(axum::middleware::from_fn_with_state(
            (d.clone(), "a2a"),
            gate,
        ));

    let acp = Router::new()
        .route("/acp/ping", get(|| async { Json(json!({})) }))
        .route(
            "/acp/agents",
            get(|State(d): State<D>| async move { Json(json!({"agents": [acp_manifest(&d)]})) }),
        )
        .route("/acp/agents/{name}", get(acp_agent))
        .route("/acp/runs", post(acp_create))
        .route("/acp/runs/{id}", get(acp_get))
        .route("/acp/runs/{id}/cancel", post(acp_cancel))
        .route("/acp/runs/{id}/events", get(acp_events))
        .layer(axum::middleware::from_fn_with_state(d.clone(), auth))
        .layer(axum::middleware::from_fn_with_state(
            (d.clone(), "acp"),
            gate,
        ));

    Router::new().merge(mcp).merge(a2a).merge(card).merge(acp)
}

// ------------------------------------------------------------------ shared task store (A2A tasks, ACP runs)
struct Store {
    a2a: VecDeque<Value>,
    acp: VecDeque<Value>,
}
fn store() -> &'static Mutex<Store> {
    static S: OnceLock<Mutex<Store>> = OnceLock::new();
    S.get_or_init(|| {
        Mutex::new(Store {
            a2a: VecDeque::new(),
            acp: VecDeque::new(),
        })
    })
}
const KEEP: usize = 500;
fn put(q: &mut VecDeque<Value>, key: &str, v: Value) {
    if let Some(x) = q.iter_mut().find(|x| x[key] == v[key]) {
        *x = v;
        return;
    }
    q.push_back(v);
    while q.len() > KEEP {
        q.pop_front();
    }
}
fn now() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
fn uid() -> String {
    uuid::Uuid::new_v4().to_string()
}

// ------------------------------------------------------------------ A2A 1.0
async fn agent_card(State(d): State<D>) -> Response {
    let bind = d.cfg.read().interfaces.bind.clone();
    let skills: Vec<Value> = ar_core::ops::ops().iter().map(|o| json!({
        "id": o.name, "name": o.title, "description": format!("{}{}", o.summary, if o.destructive { " Destructive: include confirm=true (text: --yes)." } else { "" }),
        "tags": [if o.read_only { "read" } else { "write" }, if o.destructive { "destructive" } else { "safe" }],
        "examples": [o.name.to_string(), format!("{{\"op\":\"{}\",\"params\":{{}}}}", o.name)],
        "inputModes": ["text/plain", "application/json"], "outputModes": ["text/plain", "application/json"],
    })).collect();
    let mut r = Json(json!({
        "name": "AutoRunners",
        "description": "Supervises health-gated, self-healing self-hosted GitHub Actions runners on this PC under a hard 20-thread budget: status, telemetry, pause/resume, health checks, infra-failure re-runs, sleep/wake recovery and configuration.",
        "supportedInterfaces": [{"url": format!("http://{bind}/a2a"), "protocolBinding": "JSONRPC", "protocolVersion": "1.0"}],
        "provider": {"organization": "Recharged Ideas", "url": format!("http://{bind}/")},
        "version": ar_core::VERSION,
        "documentationUrl": format!("http://{bind}/openapi.json"),
        "capabilities": {"streaming": false, "pushNotifications": false, "extendedAgentCard": false},
        "securitySchemes": {"bearer": {"httpAuthSecurityScheme": {"scheme": "Bearer", "description": "Token from %LOCALAPPDATA%\\AutoRunners\\api-token"}}},
        "securityRequirements": [{"schemes": {"bearer": {"list": []}}}],
        "defaultInputModes": ["text/plain", "application/json"],
        "defaultOutputModes": ["text/plain", "application/json"],
        "skills": skills,
    })).into_response();
    r.headers_mut()
        .insert("cache-control", "no-store".parse().unwrap());
    r
}

fn rpc_ok(id: &Value, result: Value) -> Response {
    Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}
fn rpc_err(id: &Value, code: i64, msg: impl Into<String>) -> Response {
    Json(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": msg.into()}}))
        .into_response()
}

/// Pull the prompt text and an optional structured `{op, params}` out of A2A parts.
fn a2a_input(parts: &[Value]) -> (String, Option<Value>) {
    let text = parts
        .iter()
        .filter_map(|p| p["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let data = parts
        .iter()
        .find_map(|p| p.get("data").filter(|d| d.is_object()).cloned());
    (text, data)
}

fn a2a_task(id: &str, ctx: &str, user: &Value, state: &str, reply: Option<&Reply>) -> Value {
    let mut t = json!({"id": id, "contextId": ctx, "status": {"state": state, "timestamp": now()}, "history": [user], "artifacts": []});
    if let Some(r) = reply {
        let msg = json!({"messageId": uid(), "contextId": ctx, "taskId": id, "role": "ROLE_AGENT", "parts": [{"text": r.text}]});
        t["status"]["message"] = msg.clone();
        t["history"].as_array_mut().unwrap().push(msg);
        t["artifacts"] = json!([{"artifactId": uid(), "name": if r.op.is_empty() { "error".to_string() } else { r.op.clone() },
            "parts": [{"text": r.text, "mediaType": "text/plain"}, {"data": r.data, "mediaType": "application/json"}]}]);
        t["metadata"] = json!({"op": r.op, "ok": r.ok});
    }
    t
}

fn trim_history(mut t: Value, n: Option<i64>) -> Value {
    if let (Some(n), Some(h)) = (n, t["history"].as_array_mut()) {
        let n = n.max(0) as usize;
        if h.len() > n {
            let k = h.len() - n;
            h.drain(..k);
        }
    }
    t
}

async fn a2a_rpc(
    State(d): State<D>,
    headers: axum::http::HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    let Some(Json(req)) = body else {
        return rpc_err(&Value::Null, -32700, "parse error");
    };
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    if req["jsonrpc"] != "2.0" {
        return rpc_err(&id, -32600, "invalid request: jsonrpc must be \"2.0\"");
    }
    if let Some(v) = headers.get("a2a-version").and_then(|v| v.to_str().ok()) {
        if !v.starts_with("1.") && !v.trim().is_empty() {
            return rpc_err(
                &id,
                -32009,
                format!("A2A version {v} is not supported; this agent speaks 1.0"),
            );
        }
    }
    let p = req.get("params").cloned().unwrap_or(json!({}));
    match req["method"].as_str().unwrap_or("") {
        "SendMessage" => {
            let m = p["message"].clone();
            if !m.is_object() || !m["parts"].is_array() {
                return rpc_err(&id, -32602, "params.message with parts is required");
            }
            let mut user = m.clone();
            if user["messageId"].as_str().unwrap_or("").is_empty() {
                user["messageId"] = json!(uid());
            }
            let ctx = m["contextId"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_else(uid);
            let tid = uid();
            user["contextId"] = json!(ctx);
            user["taskId"] = json!(tid);
            let (text, data) = a2a_input(m["parts"].as_array().unwrap());
            let run = runner(&d);
            if p["configuration"]["returnImmediately"].as_bool() == Some(true) {
                let t = a2a_task(&tid, &ctx, &user, "TASK_STATE_WORKING", None);
                put(&mut store().lock().a2a, "id", t.clone());
                tokio::spawn(async move {
                    let r = agent::handle(&run, &text, data.as_ref()).await;
                    let t = a2a_task(
                        &tid,
                        &ctx,
                        &user,
                        if r.ok {
                            "TASK_STATE_COMPLETED"
                        } else {
                            "TASK_STATE_FAILED"
                        },
                        Some(&r),
                    );
                    put(&mut store().lock().a2a, "id", t);
                });
                return rpc_ok(&id, json!({"task": t}));
            }
            let r = agent::handle(&run, &text, data.as_ref()).await;
            let t = a2a_task(
                &tid,
                &ctx,
                &user,
                if r.ok {
                    "TASK_STATE_COMPLETED"
                } else {
                    "TASK_STATE_FAILED"
                },
                Some(&r),
            );
            put(&mut store().lock().a2a, "id", t.clone());
            rpc_ok(
                &id,
                json!({"task": trim_history(t, p["configuration"]["historyLength"].as_i64())}),
            )
        }
        "GetTask" => {
            let tid = p["id"].as_str().unwrap_or("");
            match store().lock().a2a.iter().find(|t| t["id"] == tid).cloned() {
                Some(t) => rpc_ok(&id, trim_history(t, p["historyLength"].as_i64())),
                None => rpc_err(&id, -32001, format!("task {tid} not found")),
            }
        }
        "ListTasks" => {
            let ctx = p["contextId"].as_str().filter(|s| !s.is_empty());
            let st = p["status"]
                .as_str()
                .filter(|s| !s.is_empty() && *s != "TASK_STATE_UNSPECIFIED");
            let size = p["pageSize"].as_i64().unwrap_or(50).clamp(1, 100) as usize;
            let all: Vec<Value> = store()
                .lock()
                .a2a
                .iter()
                .rev()
                .filter(|t| {
                    ctx.map(|c| t["contextId"] == c).unwrap_or(true)
                        && st.map(|s| t["status"]["state"] == s).unwrap_or(true)
                })
                .cloned()
                .collect();
            let start: usize = p["pageToken"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let page: Vec<Value> = all
                .iter()
                .skip(start)
                .take(size)
                .map(|t| {
                    let mut t = trim_history(t.clone(), p["historyLength"].as_i64());
                    if p["includeArtifacts"].as_bool() != Some(true) {
                        t.as_object_mut().unwrap().remove("artifacts");
                    }
                    t
                })
                .collect();
            let next = if start + size < all.len() {
                (start + size).to_string()
            } else {
                String::new()
            };
            rpc_ok(
                &id,
                json!({"tasks": page, "nextPageToken": next, "pageSize": size, "totalSize": all.len()}),
            )
        }
        "CancelTask" => {
            let tid = p["id"].as_str().unwrap_or("");
            match store().lock().a2a.iter().find(|t| t["id"] == tid) {
                Some(_) => rpc_err(
                    &id,
                    -32002,
                    "AutoRunners operations are not cancelable once started",
                ),
                None => rpc_err(&id, -32001, format!("task {tid} not found")),
            }
        }
        "SendStreamingMessage" | "SubscribeToTask" => rpc_err(
            &id,
            -32004,
            "streaming is not supported (capabilities.streaming=false); use SendMessage",
        ),
        "CreateTaskPushNotificationConfig"
        | "GetTaskPushNotificationConfig"
        | "ListTaskPushNotificationConfigs"
        | "DeleteTaskPushNotificationConfig" => {
            rpc_err(&id, -32003, "push notifications are not supported")
        }
        "GetExtendedAgentCard" => rpc_err(&id, -32007, "no extended agent card"),
        m => rpc_err(&id, -32601, format!("method not found: {m}")),
    }
}

// ------------------------------------------------------------------ Agent Communication Protocol (BeeAI REST)
const ACP_AGENT: &str = "autorunners";
fn acp_manifest(_d: &D) -> Value {
    json!({"name": ACP_AGENT, "description": "AutoRunners runner supervisor. Send an operation as text (`status`, `pause pool=td-win`, `stop pool=td-linux --yes`, `help`) or as an application/json part {\"op\":..., \"params\":{...}}.",
        "input_content_types": ["text/plain", "application/json"], "output_content_types": ["text/plain", "application/json"],
        "metadata": {"programming_language": "Rust", "framework": "AutoRunners", "natural_languages": ["en"], "tags": ["ci", "github-actions", "runners"],
            "capabilities": ar_core::ops::ops().iter().map(|o| json!({"name": o.name, "description": o.summary})).collect::<Vec<_>>()}})
}
fn acp_error(code: StatusCode, kind: &str, msg: impl Into<String>) -> Response {
    (code, Json(json!({"code": kind, "message": msg.into()}))).into_response()
}

async fn acp_agent(State(d): State<D>, Path(name): Path<String>) -> Response {
    if name != ACP_AGENT {
        return acp_error(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("agent {name} not found"),
        );
    }
    Json(acp_manifest(&d)).into_response()
}

fn acp_input(input: &[Value]) -> (String, Option<Value>) {
    let mut text = vec![];
    let mut data = None;
    for m in input {
        for p in m["parts"].as_array().cloned().unwrap_or_default() {
            let ct = p["content_type"].as_str().unwrap_or("text/plain");
            let c = p["content"].as_str().unwrap_or("");
            if ct.starts_with("application/json") {
                if let Ok(v) = serde_json::from_str::<Value>(c) {
                    if v.is_object() {
                        data = Some(v);
                    }
                }
            } else if ct.starts_with("text/") {
                text.push(c.to_string());
            }
        }
    }
    (text.join("\n"), data)
}

fn acp_out(r: &Reply) -> Value {
    let t = now();
    json!({"role": format!("agent/{ACP_AGENT}"), "parts": [
        {"content_type": "text/plain", "content": r.text, "content_encoding": "plain"},
        {"content_type": "application/json", "content": r.data.to_string(), "content_encoding": "plain", "name": if r.op.is_empty() { "error".to_string() } else { r.op.clone() }}],
        "created_at": t, "completed_at": t})
}

fn acp_run(id: &str, session: &Value, status: &str, created: &str, r: Option<&Reply>) -> Value {
    let mut v = json!({"run_id": id, "agent_name": ACP_AGENT, "session_id": session, "status": status, "await_request": null, "output": [], "error": null, "created_at": created, "finished_at": null});
    if let Some(r) = r {
        v["output"] = json!([acp_out(r)]);
        v["finished_at"] = json!(now());
        if !r.ok {
            v["status"] = json!("failed");
            v["error"] = json!({"code": "invalid_input", "message": r.text});
        }
    }
    v
}

fn acp_events_for(run: &Value) -> Vec<Value> {
    let mut created = run.clone();
    created["status"] = json!("created");
    created["output"] = json!([]);
    created["finished_at"] = Value::Null;
    created["error"] = Value::Null;
    let mut working = created.clone();
    working["status"] = json!("in-progress");
    let mut ev = vec![
        json!({"type": "run.created", "run": created}),
        json!({"type": "run.in-progress", "run": working}),
    ];
    for m in run["output"].as_array().cloned().unwrap_or_default() {
        let mut m0 = m.clone();
        m0["parts"] = json!([]);
        ev.push(json!({"type": "message.created", "message": m0}));
        for p in m["parts"].as_array().cloned().unwrap_or_default() {
            ev.push(json!({"type": "message.part", "part": p}));
        }
        ev.push(json!({"type": "message.completed", "message": m}));
    }
    match run["status"].as_str() {
        Some("completed") => ev.push(json!({"type": "run.completed", "run": run})),
        Some("failed") => ev.push(json!({"type": "run.failed", "run": run})),
        _ => {}
    }
    ev
}

async fn acp_create(State(d): State<D>, body: axum::body::Bytes) -> Response {
    // acp-sdk posts the run as raw JSON without an application/json content-type, so parse the bytes directly.
    let b: Value = match serde_json::from_slice(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ => {
            return acp_error(
                StatusCode::BAD_REQUEST,
                "invalid_input",
                "JSON object body required",
            )
        }
    };
    if b["agent_name"].as_str() != Some(ACP_AGENT) {
        return acp_error(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("agent {} not found", b["agent_name"]),
        );
    }
    let Some(input) = b["input"].as_array().cloned() else {
        return acp_error(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            "input must be a list of messages",
        );
    };
    let session = b
        .get("session_id")
        .cloned()
        .filter(|v| !v.is_null())
        .or_else(|| b["session"]["id"].as_str().map(|s| json!(s)))
        .unwrap_or_else(|| json!(uid()));
    let mode = b["mode"].as_str().unwrap_or("sync").to_string();
    let id = uid();
    let created = now();
    let (text, data) = acp_input(&input);
    let run = runner(&d);
    match mode.as_str() {
        "async" => {
            let v = acp_run(&id, &session, "in-progress", &created, None);
            put(&mut store().lock().acp, "run_id", v.clone());
            tokio::spawn(async move {
                let r = agent::handle(&run, &text, data.as_ref()).await;
                put(
                    &mut store().lock().acp,
                    "run_id",
                    acp_run(&id, &session, "completed", &created, Some(&r)),
                );
            });
            (StatusCode::ACCEPTED, Json(v)).into_response()
        }
        "stream" => {
            let r = agent::handle(&run, &text, data.as_ref()).await;
            let v = acp_run(&id, &session, "completed", &created, Some(&r));
            put(&mut store().lock().acp, "run_id", v.clone());
            let evs = acp_events_for(&v);
            let s = futures_util::stream::iter(
                evs.into_iter()
                    .map(|e| Ok::<_, Infallible>(SseEvent::default().data(e.to_string()))),
            );
            Sse::new(s).into_response()
        }
        _ => {
            let r = agent::handle(&run, &text, data.as_ref()).await;
            let v = acp_run(&id, &session, "completed", &created, Some(&r));
            put(&mut store().lock().acp, "run_id", v.clone());
            Json(v).into_response()
        }
    }
}

async fn acp_get(Path(id): Path<String>) -> Response {
    match store()
        .lock()
        .acp
        .iter()
        .find(|r| r["run_id"] == id.as_str())
        .cloned()
    {
        Some(v) => Json(v).into_response(),
        None => acp_error(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("run {id} not found"),
        ),
    }
}
async fn acp_events(Path(id): Path<String>) -> Response {
    match store()
        .lock()
        .acp
        .iter()
        .find(|r| r["run_id"] == id.as_str())
        .cloned()
    {
        Some(v) => Json(json!({"events": acp_events_for(&v)})).into_response(),
        None => acp_error(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("run {id} not found"),
        ),
    }
}
async fn acp_cancel(Path(id): Path<String>) -> Response {
    match store()
        .lock()
        .acp
        .iter()
        .find(|r| r["run_id"] == id.as_str())
        .cloned()
    {
        Some(v) => acp_error(
            StatusCode::CONFLICT,
            "invalid_input",
            format!(
                "run {id} is {} and cannot be cancelled",
                v["status"].as_str().unwrap_or("?")
            ),
        ),
        None => acp_error(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("run {id} not found"),
        ),
    }
}
