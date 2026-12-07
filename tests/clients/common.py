"""Shared helpers for the AutoRunners interface smoke tests (real SDK clients against the running service)."""
import json, os, pathlib

LOCAL = pathlib.Path(os.environ.get("LOCALAPPDATA", "")) / "AutoRunners"
BASE = "http://127.0.0.1:47800"
try:
    BASE = json.loads((LOCAL / "endpoint.json").read_text())["base"]
except Exception:
    pass
TOKEN = (LOCAL / "api-token").read_text().strip()
AUTH = {"Authorization": f"Bearer {TOKEN}"}
CLI = str(pathlib.Path(os.environ.get("LOCALAPPDATA", "")) / "Programs" / "AutoRunners" / "autorunners.exe")

results = []
def check(name, ok, detail=""):
    results.append((name, bool(ok)))
    print(f"[{'PASS' if ok else 'FAIL'}] {name}" + (f" :: {detail}" if detail else ""), flush=True)
def summary(title):
    p = sum(1 for _, ok in results if ok)
    print(f"== {title}: {p}/{len(results)} passed", flush=True)
    return 0 if p == len(results) else 1
