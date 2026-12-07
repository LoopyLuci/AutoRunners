"""MCP over stdio (`autorunners mcp`) and Streamable HTTP (/mcp) with the official Python SDK."""
import asyncio, json, sys
import httpx, httpx2
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
from mcp.client.streamable_http import streamable_http_client
from common import BASE, AUTH, CLI, check, summary

def text_of(r):
    sc = getattr(r, "structured_content", None) or getattr(r, "structuredContent", None)
    if sc: return json.dumps(sc)[:160]
    return " ".join(getattr(c, "text", "") for c in (r.content or []))[:160]

async def exercise(s, tag):
    init = await s.initialize()
    info = getattr(init, "server_info", None) or getattr(init, "serverInfo", None)
    check(f"{tag}: initialize", init is not None, f"server={getattr(info, 'name', '?')} {getattr(info, 'version', '')}")
    tools = (await s.list_tools()).tools
    names = [t.name for t in tools]
    check(f"{tag}: list_tools", len(names) >= 30 and "status" in names, f"{len(names)} tools")
    stop = next((t for t in tools if t.name == "stop"), None)
    ann = getattr(stop, "annotations", None)
    check(f"{tag}: stop is annotated destructive", ann is not None and (getattr(ann, "destructive_hint", None) or getattr(ann, "destructiveHint", None)) is True)
    r = await s.call_tool("status", {})
    err = getattr(r, "is_error", None) if hasattr(r, "is_error") else getattr(r, "isError", None)
    check(f"{tag}: call_tool status", not err, text_of(r))
    r = await s.call_tool("stop", {})
    err = getattr(r, "is_error", None) if hasattr(r, "is_error") else getattr(r, "isError", None)
    check(f"{tag}: destructive stop without confirm is refused", err is True, text_of(r))
    res = (await s.list_resources()).resources
    uris = [str(x.uri) for x in res]
    check(f"{tag}: list_resources", "autorunners://status" in uris, ", ".join(uris))
    rr = await s.read_resource("autorunners://telemetry")
    body = getattr(rr.contents[0], "text", "")
    check(f"{tag}: read_resource telemetry", "threads" in body.lower(), body[:120])

async def main():
    async with stdio_client(StdioServerParameters(command=CLI, args=["mcp"])) as (r, w):
        async with ClientSession(r, w) as s:
            await exercise(s, "mcp-stdio")
    async with httpx2.AsyncClient(headers=AUTH, timeout=60) as hc:
        async with streamable_http_client(f"{BASE}/mcp", http_client=hc) as streams:
            r, w = streams[0], streams[1]
            async with ClientSession(r, w) as s:
                await exercise(s, "mcp-http")
    async with httpx.AsyncClient(timeout=10) as raw:
        x = await raw.post(f"{BASE}/mcp", json={"jsonrpc": "2.0", "id": 1, "method": "ping"}, headers={"Accept": "application/json, text/event-stream"})
        check("mcp-http: no token -> 401", x.status_code == 401, f"HTTP {x.status_code}")

asyncio.run(main())
sys.exit(summary("MCP"))
