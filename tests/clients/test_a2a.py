"""A2A v1.0 (JSON-RPC binding) with the official a2a-sdk client."""
import asyncio, sys, uuid
import httpx
from a2a.client import A2ACardResolver, ClientConfig, ClientFactory
from a2a.types import TaskState, GetTaskRequest, ListTasksRequest, Message, Part, Role, SendMessageRequest
from common import BASE, AUTH, check, summary

def msg(text):
    return SendMessageRequest(message=Message(role=Role.ROLE_USER, message_id=str(uuid.uuid4()), parts=[Part(text=text)]))

async def send(client, text):
    out = []
    async for ev in client.send_message(msg(text)):
        out.append(ev)
    return out

def task_of(evs):
    for ev in evs:
        t = ev[0] if isinstance(ev, tuple) else ev
        if hasattr(t, "HasField") and t.HasField("task"): return t.task
        if hasattr(t, "id") and hasattr(t, "status"): return t
    return None

def st(t): return TaskState.Name(t.status.state)

def text_of(task):
    parts = []
    for a in task.artifacts: parts += [p.text for p in a.parts if p.text]
    if task.status.HasField("message"): parts += [p.text for p in task.status.message.parts if p.text]
    return " ".join(parts)[:160]

async def main():
    async with httpx.AsyncClient(headers=AUTH, timeout=60) as hc:
        card = await A2ACardResolver(hc, BASE).get_agent_card()
        check("a2a: agent card resolved", card.name == "AutoRunners", f"{card.name} v{card.version}, {len(card.skills)} skills, iface {card.supported_interfaces[0].url}")
        client = ClientFactory(ClientConfig(streaming=False, httpx_client=hc)).create(card)
        t = task_of(await send(client, "status"))
        check("a2a: SendMessage status -> completed task", t is not None and st(t) == "TASK_STATE_COMPLETED", f"task {t.id if t else None}: {text_of(t) if t else ''}")
        g = await client.get_task(GetTaskRequest(id=t.id))
        check("a2a: GetTask returns the same task", g.id == t.id, f"state={st(g)}")
        lt = await client.list_tasks(ListTasksRequest())
        check("a2a: ListTasks includes it", any(x.id == t.id for x in lt.tasks), f"{len(lt.tasks)} tasks")
        s = task_of(await send(client, "stop"))
        txt = text_of(s) if s else ""
        check("a2a: destructive stop without --yes is refused", s is not None and st(s) != "TASK_STATE_COMPLETED" and ("confirm" in txt.lower() or "--yes" in txt), f"state={st(s) if s else None}: {txt}")
        try:
            await client.get_task(GetTaskRequest(id="does-not-exist"))
            check("a2a: GetTask unknown id -> error", False)
        except Exception as e:
            check("a2a: GetTask unknown id -> error", True, type(e).__name__ + ": " + str(e)[:100])
    async with httpx.AsyncClient(timeout=10) as raw:
        x = await raw.post(f"{BASE}/a2a", json={"jsonrpc": "2.0", "id": 1, "method": "GetTask", "params": {"id": "x"}})
        check("a2a: no token -> 401", x.status_code == 401, f"HTTP {x.status_code}")

asyncio.run(main())
sys.exit(summary("A2A"))
