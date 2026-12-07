"""Agent Client Protocol over stdio (`autorunners acp`) with the official Python SDK (agent-client-protocol)."""
import asyncio, os, sys
import acp
from acp import spawn_agent_process, PROTOCOL_VERSION
from acp.schema import AllowedOutcome, DeniedOutcome, RequestPermissionResponse, TextContentBlock
from common import CLI, check, summary

class Recorder(acp.Client):
    def __init__(self): self.updates = []; self.perms = []; self.decision = "reject"
    async def session_update(self, session_id, update, **kw): self.updates.append(update)
    async def request_permission(self, session_id, tool_call, options, **kw):
        self.perms.append([o.kind for o in options])
        opt = next((o for o in options if str(o.kind).startswith(self.decision)), options[-1])
        if self.decision == "cancel": return RequestPermissionResponse(outcome=DeniedOutcome(outcome="cancelled"))
        return RequestPermissionResponse(outcome=AllowedOutcome(outcome="selected", option_id=opt.option_id))

def kinds(us): return [type(u).__name__ for u in us]
def said(us): return " ".join(getattr(getattr(u, "content", None), "text", "") or "" for u in us if type(u).__name__ == "AgentMessageChunk")[:200]

async def main():
    rec = Recorder()
    async with spawn_agent_process(rec, CLI, "acp") as (conn, proc):
        init = await conn.initialize(protocol_version=PROTOCOL_VERSION)
        check("acp-client: initialize", init.protocol_version == PROTOCOL_VERSION, f"protocol {init.protocol_version}, agent {getattr(init.agent_info, 'name', '?')}")
        ses = await conn.new_session(cwd=os.getcwd(), mcp_servers=[])
        await asyncio.sleep(0.5)
        check("acp-client: session/new + available commands", bool(ses.session_id) and "AvailableCommandsUpdate" in kinds(rec.updates), f"session {ses.session_id}")
        rec.updates.clear()
        r = await conn.prompt(session_id=ses.session_id, prompt=[TextContentBlock(type="text", text="status")])
        k = kinds(rec.updates)
        check("acp-client: prompt status -> end_turn with tool call + message", str(r.stop_reason).endswith("end_turn") and "ToolCallStart" in k and "AgentMessageChunk" in k, f"{r.stop_reason}; {k}; {said(rec.updates)[:100]}")
        rec.updates.clear(); rec.perms.clear(); rec.decision = "reject"
        r = await conn.prompt(session_id=ses.session_id, prompt=[TextContentBlock(type="text", text="token_rotate")])
        check("acp-client: destructive op asks permission; reject -> not run", len(rec.perms) == 1 and "rotated" not in said(rec.updates).lower(), f"options={rec.perms}; {said(rec.updates)[:140]}")

asyncio.run(main())
sys.exit(summary("Agent Client Protocol"))
