//! MCP server (rmcp). One tool per registry operation, plus read-only resources for status, telemetry, jobs,
//! events, config and interfaces. The same handler is served over stdio (`autorunners mcp`) and over
//! streamable HTTP at /mcp in the daemon.
use crate::agent::OpRunner;
use crate::ops;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, Implementation, ListResourcesResult,
    ListToolsResult, PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse,
    ReadResourceResult, Resource, ResourceContents, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde_json::{json, Value};
use std::sync::Arc;

#[derive(Clone)]
pub struct AutoRunnersMcp {
    run: OpRunner,
}

impl AutoRunnersMcp {
    pub fn new(run: OpRunner) -> Self {
        Self { run }
    }
}

/// (uri, op, title, description)
const RESOURCES: &[(&str, &str, &str, &str)] = &[
    (
        "autorunners://status",
        "status",
        "Status",
        "Every runner slot: state, health, current job, enforced limits.",
    ),
    (
        "autorunners://telemetry",
        "telemetry",
        "Telemetry",
        "Live CPU/threads/RAM against the 20-thread budget, WSL VM, sccache hit rates.",
    ),
    (
        "autorunners://jobs",
        "jobs",
        "Job history",
        "Jobs run by AutoRunners runners with result, duration and infra/real verdict.",
    ),
    (
        "autorunners://events",
        "events",
        "Events",
        "Lifecycle, health, recovery, power (sleep/wake) and config events.",
    ),
    (
        "autorunners://config",
        "config_get",
        "Configuration",
        "Repos, pools, budgets and the computed CPU plan.",
    ),
    (
        "autorunners://interfaces",
        "interfaces",
        "Interfaces",
        "Every API surface, its endpoint, auth and on/off state.",
    ),
];

pub fn tools() -> Vec<Tool> {
    ops::ops()
        .into_iter()
        .map(|o| {
            let schema = o.params.as_object().cloned().unwrap_or_default();
            let ann = ToolAnnotations::with_title(o.title)
                .read_only(o.read_only)
                .destructive(o.destructive)
                .open_world(false);
            let desc = if o.destructive {
                format!("{} DESTRUCTIVE: pass confirm=true.", o.summary)
            } else {
                o.summary.to_string()
            };
            Tool::new(o.name, desc, Arc::new(schema))
                .with_title(o.title)
                .with_annotations(ann)
        })
        .collect()
}

fn wrap(v: Value) -> Value {
    if v.is_object() {
        v
    } else {
        json!({ "result": v })
    }
}

impl ServerHandler for AutoRunnersMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().enable_resources().build())
            .with_server_info(Implementation::new("autorunners", crate::VERSION))
            .with_instructions("AutoRunners supervises self-hosted GitHub Actions runners on this PC under a 20-thread budget. \
                Read autorunners://status first. Tools map 1:1 to operations; destructive ones (stop, pool_remove, repo_remove, \
                unregister_stale, token_rotate) refuse unless confirm=true. rerun_infra only re-runs infrastructure failures.")
    }

    async fn list_tools(
        &self,
        _r: Option<PaginatedRequestParams>,
        _c: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools()))
    }

    async fn call_tool(
        &self,
        r: CallToolRequestParams,
        _c: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let name = r.name.to_string();
        if ops::find(&name).is_none() {
            return Err(ErrorData::invalid_params(
                format!("unknown tool '{name}'"),
                None,
            ));
        }
        let args = Value::Object(r.arguments.unwrap_or_default());
        Ok(match (self.run)(name, args).await {
            Ok(v) => CallToolResult::structured(wrap(v)),
            Err(e) => CallToolResult::structured_error(json!({ "error": e })),
        }
        .into())
    }

    async fn list_resources(
        &self,
        _r: Option<PaginatedRequestParams>,
        _c: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(ListResourcesResult::with_all_items(
            RESOURCES
                .iter()
                .map(|(uri, _, t, d)| {
                    Resource::new(*uri, t.to_lowercase())
                        .with_title(*t)
                        .with_description(*d)
                        .with_mime_type("application/json")
                })
                .collect(),
        ))
    }

    async fn read_resource(
        &self,
        r: ReadResourceRequestParams,
        _c: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let Some((uri, op, _, _)) = RESOURCES.iter().find(|(u, ..)| *u == r.uri) else {
            return Err(ErrorData::resource_not_found(
                format!("no resource {}", r.uri),
                None,
            ));
        };
        let params = if *op == "events" || *op == "jobs" {
            json!({"limit": 200})
        } else {
            json!({})
        };
        match (self.run)(op.to_string(), params).await {
            Ok(v) => Ok(ReadResourceResult::new(vec![ResourceContents::text(
                serde_json::to_string_pretty(&v).unwrap_or_default(),
                *uri,
            )])
            .into()),
            Err(e) => Err(ErrorData::internal_error(e, None)),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn one_tool_per_op_with_hints() {
        let t = super::tools();
        assert_eq!(t.len(), crate::ops::ops().len());
        let stop = t.iter().find(|x| x.name == "stop").unwrap();
        assert_eq!(
            stop.annotations.as_ref().unwrap().destructive_hint,
            Some(true)
        );
    }
}
