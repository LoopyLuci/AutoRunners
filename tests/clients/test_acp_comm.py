"""Agent Communication Protocol (/acp) with the official acp-sdk client."""
import asyncio, sys
import httpx
from acp_sdk.client import Client
from common import BASE, AUTH, check, summary

def out_text(run):
    return " ".join(getattr(p, "content", "") or "" for m in (run.output or []) for p in m.parts)[:160]

async def main():
    async with Client(base_url=f"{BASE}/acp", headers=AUTH, timeout=120) as c:
        await c.ping(); check("acp: ping", True)
        agents = [a async for a in c.agents()]
        check("acp: agents lists autorunners", any(a.name == "autorunners" for a in agents), ", ".join(a.name for a in agents))
        a = await c.agent(name="autorunners"); check("acp: agent manifest", a.name == "autorunners", (a.description or "")[:100])
        r = await c.run_sync("status", agent="autorunners")
        check("acp: run_sync status completed", str(r.status).endswith("completed"), f"run {r.run_id}: {out_text(r)}")
        st = await c.run_status(run_id=r.run_id)
        check("acp: run_status", st.run_id == r.run_id, str(st.status))
        evs = [e async for e in c.run_stream("telemetry", agent="autorunners")]
        types = [getattr(e, "type", type(e).__name__) for e in evs]
        check("acp: run_stream telemetry", any("completed" in str(t) for t in types), " > ".join(map(str, types)))
        r2 = await c.run_sync("stop", agent="autorunners")
        check("acp: destructive stop without --yes is refused", not str(r2.status).endswith("completed") or "confirm" in out_text(r2).lower() or "--yes" in out_text(r2), f"{r2.status}: {out_text(r2) or (r2.error.message if r2.error else '')}")
    async with httpx.AsyncClient(timeout=10) as raw:
        x = await raw.get(f"{BASE}/acp/agents")
        check("acp: no token -> 401", x.status_code == 401, f"HTTP {x.status_code}")

asyncio.run(main())
sys.exit(summary("Agent Communication Protocol"))
