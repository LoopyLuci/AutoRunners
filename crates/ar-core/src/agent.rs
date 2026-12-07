//! Protocol-neutral agent layer. MCP, A2A, the Agent Communication Protocol and the Agent Client Protocol all
//! turn a prompt (text or a JSON `{op, params}`) into one call of the ops registry through an [`OpRunner`], so
//! every agent surface has exactly the same operations, validation and confirmation rules as the REST API.
use crate::ops;
use futures_util::future::BoxFuture;
use serde_json::{json, Map, Value};
use std::sync::Arc;

/// Runs one registry operation. The daemon passes its in-process executor; the CLI passes an HTTP client.
pub type OpRunner =
    Arc<dyn Fn(String, Value) -> BoxFuture<'static, Result<Value, String>> + Send + Sync>;

/// Short words people (and agents) type, mapped to registry operation names.
const ALIASES: &[(&str, &str)] = &[
    ("health", "health_check"),
    ("check", "health_check"),
    ("scan", "recovery_scan"),
    ("rerun", "rerun_infra"),
    ("suspend", "simulate_suspend"),
    ("sleep", "simulate_suspend"),
    ("wake", "simulate_resume"),
    ("runners", "github_runners"),
    ("config", "config_get"),
    ("validate", "config_validate"),
    ("log", "logs"),
    ("ifaces", "interfaces"),
    ("update", "updates_check"),
];

#[derive(Debug, Clone, PartialEq)]
pub enum Parsed {
    Help,
    Op { op: String, params: Value },
}

/// Parse a prompt. Accepted forms:
/// * structured data `{"op": "pause", "params": {"pool": "td-win"}}` (A2A data part, ACP JSON part, MCP args),
/// * JSON text of the same shape,
/// * `op key=value key2=value2 [--yes]`, e.g. `pause pool=td-win drain=false`, `stop pool=td-linux --yes`,
/// * `help` (or an empty prompt).
pub fn parse_prompt(text: &str, data: Option<&Value>) -> Result<Parsed, String> {
    if let Some(d) = data {
        if d.get("op").is_some() {
            return from_obj(d);
        }
    }
    let t = text.trim();
    if t.is_empty()
        || matches!(
            t.to_lowercase().as_str(),
            "help" | "?" | "/help" | "ops" | "list"
        )
    {
        return Ok(Parsed::Help);
    }
    if t.starts_with('{') {
        let v: Value = serde_json::from_str(t)
            .map_err(|e| format!("prompt looks like JSON but does not parse: {e}"))?;
        return from_obj(&v);
    }
    let mut words = t.split_whitespace();
    let first = words
        .next()
        .unwrap_or("")
        .trim_start_matches('/')
        .to_lowercase()
        .replace('-', "_");
    let op = ALIASES
        .iter()
        .find(|(a, _)| *a == first)
        .map(|(_, o)| o.to_string())
        .unwrap_or(first);
    if ops::find(&op).is_none() {
        return Err(format!(
            "unknown operation '{op}'. Say `help` for the list."
        ));
    }
    let mut params = Map::new();
    for w in words {
        if w == "--yes" || w == "-y" || w == "confirm" || w == "--confirm" {
            params.insert("confirm".into(), json!(true));
            continue;
        }
        if w == "--dry-run" || w == "dry_run" {
            params.insert("dry_run".into(), json!(true));
            continue;
        }
        let (k, v) = w
            .split_once('=')
            .ok_or_else(|| format!("expected key=value, got '{w}'"))?;
        let v = serde_json::from_str::<Value>(v).unwrap_or_else(|_| json!(v));
        params.insert(k.trim_start_matches("--").replace('-', "_"), v);
    }
    Ok(Parsed::Op {
        op,
        params: Value::Object(params),
    })
}

fn from_obj(v: &Value) -> Result<Parsed, String> {
    let op = v["op"].as_str().ok_or("`op` must be a string")?.to_string();
    if op == "help" {
        return Ok(Parsed::Help);
    }
    if ops::find(&op).is_none() {
        return Err(format!("unknown operation '{op}'"));
    }
    let params = v.get("params").cloned().unwrap_or(json!({}));
    if !params.is_object() {
        return Err("`params` must be an object".into());
    }
    Ok(Parsed::Op { op, params })
}

pub fn help_text() -> String {
    let mut s = String::from(
        "AutoRunners operations (say `<op> key=value ...`; destructive ones need `--yes`):\n",
    );
    for o in ops::ops() {
        let keys: Vec<String> = o.params["properties"]
            .as_object()
            .map(|m| m.keys().filter(|k| *k != "confirm").cloned().collect())
            .unwrap_or_default();
        s.push_str(&format!(
            "- {}{}{}: {}\n",
            o.name,
            if keys.is_empty() {
                String::new()
            } else {
                format!(" [{}]", keys.join(", "))
            },
            if o.destructive { " (destructive)" } else { "" },
            o.summary
        ));
    }
    s
}

#[derive(Debug, Clone)]
pub struct Reply {
    pub ok: bool,
    pub op: String,
    pub text: String,
    pub data: Value,
}

/// Parse and run one prompt.
pub async fn handle(run: &OpRunner, text: &str, data: Option<&Value>) -> Reply {
    match parse_prompt(text, data) {
        Err(e) => Reply {
            ok: false,
            op: String::new(),
            text: e.clone(),
            data: json!({"error": e}),
        },
        Ok(Parsed::Help) => Reply {
            ok: true,
            op: "help".into(),
            text: help_text(),
            data: serde_json::to_value(ops::ops()).unwrap_or(json!([])),
        },
        Ok(Parsed::Op { op, params }) => match run(op.clone(), params).await {
            Ok(v) => Reply {
                ok: true,
                text: summarize(&op, &v),
                op,
                data: v,
            },
            Err(e) => Reply {
                ok: false,
                text: format!("{op} failed: {e}"),
                op,
                data: json!({"error": e}),
            },
        },
    }
}

/// A short human summary of an op result (the full JSON travels alongside as structured data).
pub fn summarize(op: &str, v: &Value) -> String {
    if op == "status" {
        let mut s = format!(
            "supervisor {} | threads {}/{} | runner RAM {} MB\n",
            v["supervisor"].as_str().unwrap_or("?"),
            v["telemetry"]["threads_allocated"],
            v["telemetry"]["thread_budget"],
            v["telemetry"]["runner_mem_mb"]
                .as_f64()
                .unwrap_or(0.0)
                .round()
        );
        for sl in v["slots"].as_array().cloned().unwrap_or_default() {
            s.push_str(&format!(
                "- {} [{}] {} cpus {}{}\n",
                sl["name"].as_str().unwrap_or(""),
                sl["mode"].as_str().unwrap_or(""),
                sl["state"].as_str().unwrap_or(""),
                sl["cpus"].as_str().unwrap_or(""),
                sl["job"]["name"]
                    .as_str()
                    .map(|j| format!(" running {j}"))
                    .unwrap_or_default()
            ));
        }
        return s;
    }
    let p = serde_json::to_string_pretty(v).unwrap_or_default();
    if p.len() > 6000 {
        format!(
            "{op}: ok ({} bytes of JSON; first part)\n{}…",
            p.len(),
            &p[..p
                .char_indices()
                .take_while(|(i, _)| *i < 6000)
                .last()
                .map(|(i, _)| i)
                .unwrap_or(0)]
        )
    } else {
        format!("{op}: ok\n{p}")
    }
}

/// An [`OpRunner`] that calls the running daemon over its REST API (used by `autorunners mcp` / `autorunners acp`).
pub fn http_runner(c: crate::client::Client) -> OpRunner {
    Arc::new(move |op: String, p: Value| {
        let c = c.clone();
        Box::pin(async move { c.op(&op, p).await.map_err(|e| format!("{e:#}")) })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_text_forms() {
        assert_eq!(parse_prompt("help", None).unwrap(), Parsed::Help);
        assert_eq!(
            parse_prompt("pause pool=td-win drain=false", None).unwrap(),
            Parsed::Op {
                op: "pause".into(),
                params: json!({"pool": "td-win", "drain": false})
            }
        );
        assert_eq!(
            parse_prompt("stop pool=td-linux --yes", None).unwrap(),
            Parsed::Op {
                op: "stop".into(),
                params: json!({"pool": "td-linux", "confirm": true})
            }
        );
        assert_eq!(
            parse_prompt("health pool=td-win", None).unwrap(),
            Parsed::Op {
                op: "health_check".into(),
                params: json!({"pool": "td-win"})
            }
        );
        assert!(parse_prompt("frobnicate", None).is_err());
    }
    #[test]
    fn parses_structured_forms() {
        let d = json!({"op": "jobs", "params": {"limit": 5}});
        assert_eq!(
            parse_prompt("ignored", Some(&d)).unwrap(),
            Parsed::Op {
                op: "jobs".into(),
                params: json!({"limit": 5})
            }
        );
        assert_eq!(
            parse_prompt(r#"{"op":"status"}"#, None).unwrap(),
            Parsed::Op {
                op: "status".into(),
                params: json!({})
            }
        );
    }
}
