//! `autorunners mcp`: the MCP server on stdio. Same tools/resources as /mcp; calls the daemon's API.
use rmcp::ServiceExt;

pub async fn run() -> anyhow::Result<()> {
    let c = ar_core::client::Client::discover()?;
    let server = ar_core::mcp::AutoRunnersMcp::new(ar_core::agent::http_runner(c));
    let svc = server.serve(rmcp::transport::stdio()).await?;
    svc.waiting().await?;
    Ok(())
}
