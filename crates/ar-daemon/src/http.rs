//! Local HTTP server: versioned REST (/api/v1, generated from the ops registry), SSE stream, OpenAPI,
//! and the agent protocol endpoints (MCP streamable HTTP, A2A, Agent Communication Protocol).
use crate::daemon::D;
use crate::exec::execute;
use ar_core::model::InterfaceStatus;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, on, post, MethodFilter};
use axum::{Json, Router};
use futures_util::stream::Stream;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::convert::Infallible;

pub fn reply(r: Result<Value, String>) -> Response {
    match r {
        Ok(v) => Json(json!({"ok": true, "result": v})).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": e})),
        )
            .into_response(),
    }
}

pub fn authorized(d: &D, h: &HeaderMap) -> bool {
    let want = d.token.read().clone();
    let got = h
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.trim().to_string())
        .or_else(|| {
            h.get("x-api-key")
                .and_then(|v| v.to_str().ok())
                .map(String::from)
        });
    match got {
        Some(g) => {
            g.len() == want.len()
                && g.bytes()
                    .zip(want.bytes())
                    .fold(0u8, |a, (x, y)| a | (x ^ y))
                    == 0
        }
        None => false,
    }
}

pub async fn auth(State(d): State<D>, req: Request, next: Next) -> Response {
    if !authorized(&d, req.headers()) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"ok": false, "error": "missing or wrong API token (Authorization: Bearer <token from %LOCALAPPDATA%\\AutoRunners\\api-token>)"}))).into_response();
    }
    next.run(req).await
}

fn enabled(d: &D, which: &str) -> bool {
    let i = d.cfg.read().interfaces.clone();
    match which {
        "rest" => i.rest,
        "mcp" => i.mcp_http,
        "a2a" => i.a2a,
        "acp" => i.acp_comm,
        _ => true,
    }
}
pub async fn gate(
    State((d, which)): State<(D, &'static str)>,
    req: Request,
    next: Next,
) -> Response {
    if !enabled(&d, which) {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"ok": false, "error": format!("the {which} interface is turned off in AutoRunners settings")}))).into_response();
    }
    next.run(req).await
}

async fn ops_post(State(d): State<D>, Json(body): Json<Value>) -> Response {
    let op = body["op"].as_str().unwrap_or("").to_string();
    reply(execute(&d, &op, body.get("params").cloned().unwrap_or(json!({}))).await)
}

fn merge(mut base: Value, extra: HashMap<String, String>) -> Value {
    if !base.is_object() {
        base = json!({});
    }
    for (k, v) in extra {
        let val = if v == "true" {
            json!(true)
        } else if v == "false" {
            json!(false)
        } else if let Ok(n) = v.parse::<u64>() {
            json!(n)
        } else {
            json!(v)
        };
        base[k] = val;
    }
    base
}

async fn stream(State(d): State<D>) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    let mut ev = d.events.tx.subscribe();
    let mut te = d.tele_tx.subscribe();
    let s = async_stream::stream! {
        yield Ok(SseEvent::default().event("hello").data(json!({"version": ar_core::VERSION}).to_string()));
        loop {
            tokio::select! {
                e = ev.recv() => match e { Ok(e) => yield Ok(SseEvent::default().event("event").id(e.id.to_string()).data(serde_json::to_string(&e).unwrap())), Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue, Err(_) => break },
                t = te.recv() => match t { Ok(t) => yield Ok(SseEvent::default().event("telemetry").data(serde_json::to_string(&t).unwrap())), Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue, Err(_) => break },
            }
        }
    };
    Sse::new(s).keep_alive(KeepAlive::default())
}

pub fn interfaces(d: &D) -> Vec<InterfaceStatus> {
    let c = d.cfg.read().clone();
    let b = &c.interfaces.bind;
    let tok = format!("Bearer token ({})", ar_core::client::token_path().display());
    let i = |id: &str,
             title: &str,
             en: bool,
             tr: &str,
             ep: String,
             auth: &str,
             spec: &str,
             notes: &str| InterfaceStatus {
        id: id.into(),
        title: title.into(),
        enabled: en,
        transport: tr.into(),
        endpoint: ep,
        auth: auth.into(),
        spec: spec.into(),
        notes: notes.into(),
    };
    vec![
        i(
            "rest",
            "REST API",
            c.interfaces.rest,
            "HTTP/JSON",
            format!("http://{b}/api/v1"),
            &tok,
            "OpenAPI 3.1",
            &format!("spec: http://{b}/openapi.json"),
        ),
        i(
            "sse",
            "Telemetry stream",
            c.interfaces.rest,
            "Server-Sent Events",
            format!("http://{b}/api/v1/stream"),
            &tok,
            "text/event-stream",
            "events: event, telemetry",
        ),
        i(
            "cli",
            "CLI",
            true,
            "process",
            "autorunners.exe".into(),
            "reads the token file",
            "autorunners --help",
            "every operation, --json output",
        ),
        i(
            "mcp_stdio",
            "MCP (stdio)",
            true,
            "stdio",
            "autorunners mcp".into(),
            "reads the token file",
            "Model Context Protocol (rmcp)",
            "for agents that spawn tools",
        ),
        i(
            "mcp_http",
            "MCP (streamable HTTP)",
            c.interfaces.mcp_http,
            "Streamable HTTP",
            format!("http://{b}/mcp"),
            &tok,
            "Model Context Protocol (rmcp)",
            "",
        ),
        i(
            "a2a",
            "A2A (Agent2Agent)",
            c.interfaces.a2a,
            "JSON-RPC 2.0 over HTTP",
            format!("http://{b}/a2a"),
            &tok,
            "A2A 1.0",
            &format!("agent card: http://{b}/.well-known/agent-card.json"),
        ),
        i(
            "acp_comm",
            "Agent Communication Protocol (BeeAI/IBM, agent-to-agent REST)",
            c.interfaces.acp_comm,
            "REST",
            format!("http://{b}/acp"),
            &tok,
            "ACP 0.2 (archived; merged into A2A)",
            "kept for older BeeAI clients",
        ),
        i(
            "acp_client",
            "Agent Client Protocol (Zed, editor-to-agent)",
            true,
            "JSON-RPC over stdio",
            "autorunners acp".into(),
            "reads the token file",
            "agentclientprotocol.com",
            "editors launch it as an agent",
        ),
    ]
}

pub fn router(d: D) -> Router {
    let mut api: Router<D> = Router::new()
        .route("/api/v1/ops", post(ops_post))
        .route("/api/v1/stream", get(stream));
    for o in ar_core::ops::ops() {
        let name = o.name;
        let mf = match o.method {
            "GET" => MethodFilter::GET,
            "POST" => MethodFilter::POST,
            "PUT" => MethodFilter::PUT,
            "PATCH" => MethodFilter::PATCH,
            "DELETE" => MethodFilter::DELETE,
            _ => MethodFilter::POST,
        };
        let is_get = o.method == "GET";
        api = api.route(
            o.path,
            on(
                mf,
                move |State(d): State<D>,
                      path: Option<Path<HashMap<String, String>>>,
                      Query(q): Query<HashMap<String, String>>,
                      body: Option<Json<Value>>| async move {
                    let mut p = if is_get {
                        json!({})
                    } else {
                        body.map(|b| b.0).unwrap_or(json!({}))
                    };
                    p = merge(p, q);
                    if let Some(Path(pp)) = path {
                        for (k, v) in pp {
                            p[k] = json!(v.replace('~', "/"));
                        }
                    }
                    reply(execute(&d, name, p).await)
                },
            ),
        );
    }
    let api = api
        .layer(axum::middleware::from_fn_with_state(d.clone(), auth))
        .layer(axum::middleware::from_fn_with_state(
            (d.clone(), "rest"),
            gate,
        ));
    let open = Router::new()
        .route(
            "/api/v1/ping",
            get(|| async {
                Json(json!({"ok": true, "service": "autorunners", "version": ar_core::VERSION}))
            }),
        )
        .route(
            "/openapi.json",
            get(|| async { Json(ar_core::ops::openapi(ar_core::VERSION)) }),
        );
    let mut r = Router::new().merge(api).merge(open);
    r = r.merge(crate::agents::routes(d.clone()));
    r.with_state(d)
}

pub async fn serve(d: D) -> anyhow::Result<()> {
    let bind = d.cfg.read().interfaces.bind.clone();
    if !bind.starts_with("127.0.0.1:")
        && !bind.starts_with("localhost:")
        && !bind.starts_with("[::1]:")
    {
        d.ev(
            "interface",
            "warn",
            None,
            format!("API bound to non-loopback address {bind}"),
        );
    }
    let l = tokio::net::TcpListener::bind(&bind).await?;
    std::fs::write(ar_core::client::endpoint_path(), json!({"base": format!("http://{bind}"), "pid": std::process::id(), "version": ar_core::VERSION}).to_string())?;
    d.ev(
        "interface",
        "info",
        None,
        format!("API listening on http://{bind}"),
    );
    let app = router(d.clone());
    axum::serve(l, app).await?;
    Ok(())
}
