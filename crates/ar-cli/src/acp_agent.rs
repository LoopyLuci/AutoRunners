//! `autorunners acp`: an Agent Client Protocol (Zed's editor-to-agent protocol) agent on stdio, built on the
//! official `agent-client-protocol` crate. A session is a conversation with the runner supervisor; each prompt
//! is one operation (`status`, `pause pool=td-win`, `/health_check pool=td-linux`, `help`). Every operation is
//! shown as a tool call, destructive ones ask the editor for permission first (session/request_permission),
//! and the registry is advertised as slash commands.
use agent_client_protocol::v1::schema::{
    AgentCapabilities, AvailableCommand, AvailableCommandsUpdate, ContentBlock, ContentChunk,
    Implementation, InitializeRequest, InitializeResponse, NewSessionRequest, NewSessionResponse,
    PermissionOption, PermissionOptionKind, PromptRequest, PromptResponse,
    RequestPermissionOutcome, RequestPermissionRequest, SessionNotification, SessionUpdate,
    StopReason, TextContent, ToolCall, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
    ToolKind,
};
use agent_client_protocol::{Agent, Stdio};
use ar_core::agent::{self, Parsed};
use serde_json::{json, Value};

fn text(s: impl Into<String>) -> SessionUpdate {
    SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
        s.into(),
    ))))
}

pub async fn run() -> anyhow::Result<()> {
    let client = ar_core::client::Client::discover()?;
    let runner = ar_core::agent::http_runner(client);
    let r2 = runner.clone();
    Agent.v1().name("autorunners")
        .on_receive_request(async move |req: InitializeRequest, responder, _cx| {
            responder.respond(InitializeResponse::new(req.protocol_version)
                .agent_capabilities(AgentCapabilities::new())
                .agent_info(Implementation::new("autorunners", ar_core::VERSION).title("AutoRunners".to_string())))
        }, agent_client_protocol::on_receive_request!())
        .on_receive_request(async move |_req: NewSessionRequest, responder, cx| {
            let sid = uuid_like();
            responder.respond(NewSessionResponse::new(sid.clone()))?;
            // Advertise every operation as a slash command.
            let cmds: Vec<AvailableCommand> = ar_core::ops::ops().iter().map(|o| AvailableCommand::new(o.name, o.summary)).collect();
            cx.send_notification(SessionNotification::new(sid, SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(cmds))))
        }, agent_client_protocol::on_receive_request!())
        .on_receive_request(async move |req: PromptRequest, responder, cx| {
            let run = r2.clone();
            let c2 = cx.clone();
            // Work happens off the dispatch loop so the permission round-trip can't deadlock it.
            cx.spawn(async move {
                let sid = req.session_id.clone();
                let mut prompt = String::new(); let mut data: Option<Value> = None;
                for b in &req.prompt { if let ContentBlock::Text(t) = b { let s = t.text.trim(); if s.starts_with('{') { data = serde_json::from_str(s).ok(); } prompt.push_str(s); prompt.push('\n'); } }
                let parsed = agent::parse_prompt(&prompt, data.as_ref());
                match parsed {
                    Err(e) => { c2.send_notification(SessionNotification::new(sid, text(format!("{e}\n\n{}", agent::help_text()))))?; }
                    Ok(Parsed::Help) => { c2.send_notification(SessionNotification::new(sid, text(agent::help_text())))?; }
                    Ok(Parsed::Op { op, mut params }) => {
                        let spec = ar_core::ops::find(&op).unwrap();
                        let tc_id = format!("ar-{op}-{}", uuid_like());
                        let kind = if spec.read_only { ToolKind::Read } else if spec.destructive { ToolKind::Delete } else { ToolKind::Execute };
                        c2.send_notification(SessionNotification::new(sid.clone(), SessionUpdate::ToolCall(
                            ToolCall::new(tc_id.clone(), format!("{} {}", spec.title, params)).kind(kind).status(ToolCallStatus::Pending).raw_input(params.clone()))))?;
                        if spec.destructive && params["confirm"].as_bool() != Some(true) {
                            let ask = RequestPermissionRequest::new(sid.clone(),
                                ToolCallUpdate::new(tc_id.clone(), ToolCallUpdateFields::new().title(format!("{} (destructive)", spec.title))),
                                vec![PermissionOption::new("allow", format!("Run {}", spec.title), PermissionOptionKind::AllowOnce),
                                     PermissionOption::new("reject", "Cancel", PermissionOptionKind::RejectOnce)]);
                            let ans = c2.send_request(ask).block_task().await?;
                            let allowed = matches!(&ans.outcome, RequestPermissionOutcome::Selected(s) if &*s.option_id.0 == "allow");
                            if !allowed {
                                c2.send_notification(SessionNotification::new(sid.clone(), SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(tc_id.clone(), ToolCallUpdateFields::new().status(ToolCallStatus::Failed)))))?;
                                c2.send_notification(SessionNotification::new(sid, text(format!("{op} was not run (permission declined)."))))?;
                                return responder.respond(PromptResponse::new(StopReason::EndTurn));
                            }
                            params["confirm"] = json!(true);
                        }
                        c2.send_notification(SessionNotification::new(sid.clone(), SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(tc_id.clone(), ToolCallUpdateFields::new().status(ToolCallStatus::InProgress)))))?;
                        let res = run(op.clone(), params).await;
                        let (ok, body, raw) = match res { Ok(v) => (true, agent::summarize(&op, &v), v), Err(e) => (false, format!("{op} failed: {e}"), json!({"error": e})) };
                        c2.send_notification(SessionNotification::new(sid.clone(), SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(tc_id,
                            ToolCallUpdateFields::new().status(if ok { ToolCallStatus::Completed } else { ToolCallStatus::Failed }).raw_output(raw)))))?;
                        c2.send_notification(SessionNotification::new(sid, text(body)))?;
                    }
                }
                responder.respond(PromptResponse::new(StopReason::EndTurn))
            })
        }, agent_client_protocol::on_receive_request!())
        .connect_to(Stdio::new())
        .await
        .map_err(|e| anyhow::anyhow!("ACP connection ended with an error: {e:?}"))?;
    let _ = runner;
    Ok(())
}

fn uuid_like() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:x}-{:x}", n, std::process::id())
}
