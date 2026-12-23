#!/usr/bin/env python3
"""AutoRunners's local CI: what a change must pass before it is pushed, run on this machine.

    python ci/pipeline.py                  every stage, stopping at the first failure
    python ci/pipeline.py --keep-going     run the later stages even after a failure
    python ci/pipeline.py --only test      one stage, by part of its name (repeat --only for more)
    git config core.hooksPath .githooks    run it on every `git push` (skip once: git push --no-verify)

GitHub Actions is not used: this script is the check.

Stages: a preflight (cargo, rustfmt, clippy, free disk space), then the steps of .devplat/ci.yml, which is the one
definition of this repository's CI. Change a check there, not here. Each step runs in PowerShell on Windows (sh
elsewhere), as DevPlat runs it, and the job's timeout_minutes covers all steps together.

The stages check the working tree, so uncommitted changes are included. Cargo runs 6 jobs at once
(CARGO_BUILD_JOBS changes that). Each run writes target/ci/<time>.log and target/ci/latest.json.
Python 3.9 or newer, standard library only.
"""
from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "target" / "ci"
DEFINITION = ROOT / ".devplat" / "ci.yml"
MIN_FREE_GB = 5
# A git hook points these at its repository. A test that runs git must not inherit them.
GIT_VARIABLES = ("GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY",
                 "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_PREFIX")


def definition() -> tuple[list, float]:
    """The steps (name, command) of .devplat/ci.yml and its job timeout in seconds.

    This reads only the shape that file has: one job whose steps are `name` and a one-line `run`. Anything else is an
    error, so that a check is never dropped or run differently without anyone noticing."""
    lines = [line.rstrip() for line in DEFINITION.read_text(encoding="utf-8").splitlines()]
    lines = [line for line in lines if line.strip() and not line.lstrip().startswith("#")]
    steps, minutes, steps_indent, blocks = [], 30.0, None, 0
    for line in lines:
        indent, text = len(line) - len(line.lstrip()), line.strip()
        if steps_indent is not None and indent <= steps_indent:
            steps_indent = None
        if steps_indent is None:
            if text == "steps:":
                steps_indent, blocks = indent, blocks + 1
            elif text.startswith("timeout_minutes:"):
                minutes = float(text.split(":", 1)[1])
            continue
        if text.startswith("- "):
            steps.append({})
            text = text[2:]
        key, colon, value = text.partition(":")
        value = value.strip()
        if len(value) > 1 and value[0] == value[-1] and value[0] in "\"'":
            value = value[1:-1]
        if not steps or not colon or key not in ("name", "run") or value in ("", "|", ">", "|-", ">-"):
            raise ValueError(f"ci/pipeline.py cannot read this step line: {line.strip()!r}")
        steps[-1][key] = value
    if blocks != 1 or not steps or any("run" not in step for step in steps):
        raise ValueError("ci/pipeline.py expects one job with steps that each have a `run` command")
    return [(step.get("name", step["run"]), step["run"]) for step in steps], minutes * 60


def shell(command: str) -> list:
    if os.name != "nt":
        return ["sh", "-c", command]
    script = f"$ErrorActionPreference = 'Stop'; {command}; if (-not $?) {{ exit [Math]::Max(1, [int]$LASTEXITCODE) }}"
    return [shutil.which("pwsh") or "powershell", "-NoProfile", "-NonInteractive", "-Command", script]


def environment() -> dict:
    env = {k: v for k, v in os.environ.items() if k not in GIT_VARIABLES}
    env.setdefault("CARGO_BUILD_JOBS", "6")
    env.update({"CARGO_TERM_COLOR": "never", "CARGO_TERM_PROGRESS_WHEN": "never"})
    return env


def run(cmd: list, log: Path, timeout: float) -> int:
    """Run one command with its output in the log. On a timeout the whole process tree is killed."""
    with open(log, "a", encoding="utf-8", errors="replace") as out:
        out.write(f"\n$ {subprocess.list2cmdline(cmd)}\n")
        out.flush()
        try:
            p = subprocess.Popen(cmd, cwd=ROOT, env=environment(), stdin=subprocess.DEVNULL, stdout=out,
                                 stderr=subprocess.STDOUT, start_new_session=os.name != "nt")
        except FileNotFoundError:
            out.write(f"not found on PATH: {cmd[0]}\n")
            return 127
        try:
            return p.wait(timeout=timeout)
        except (subprocess.TimeoutExpired, KeyboardInterrupt) as stop:
            if os.name == "nt":
                subprocess.run(["taskkill", "/PID", str(p.pid), "/T", "/F"], capture_output=True)
            else:
                os.killpg(p.pid, 9)
            p.wait()
            if isinstance(stop, KeyboardInterrupt):
                raise
            out.write(f"\ntimed out after {timeout:.0f}s\n")
            return 124


def preflight(log: Path) -> bool:
    for cmd in (["cargo", "--version"], ["cargo", "fmt", "--version"], ["cargo", "clippy", "--version"]):
        if run(cmd, log, 120) != 0:
            print(f"  `{' '.join(cmd)}` failed: install Rust with rustfmt and clippy (https://rustup.rs)")
            return False
    free = shutil.disk_usage(ROOT).free / 1e9
    if free < MIN_FREE_GB and not os.environ.get("CARGO_TARGET_DIR"):
        print(f"  only {free:.1f} GB free on this drive; {MIN_FREE_GB} GB is needed")
        return False
    return True


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--only", action="append", metavar="NAME")
    ap.add_argument("--keep-going", action="store_true")
    args = ap.parse_args()
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(errors="replace")
    try:
        steps, budget = definition()
    except (OSError, ValueError) as error:
        print(f"{DEFINITION}: {error}")
        return 1
    stages = [("preflight", None), *steps]
    if args.only:
        unmatched = [w for w in args.only if not any(w.lower() in name.lower() for name, _ in stages)]
        if unmatched:
            ap.error(f"no stage named like {', '.join(unmatched)}; stages: {'; '.join(n for n, _ in stages)}")
        stages = [(n, c) for n, c in stages if any(w.lower() in n.lower() for w in args.only)]
    OUT.mkdir(parents=True, exist_ok=True)
    log = OUT / f"{time.strftime('%Y%m%d-%H%M%S')}-{os.getpid()}.log"
    results = []
    deadline = time.monotonic() + budget
    for name, command in stages:
        print(f"=== {name} ===", flush=True)
        began = time.monotonic()
        if command is None:
            ok = preflight(log)
        else:
            before = log.stat().st_size if log.exists() else 0
            with open(log, "a", encoding="utf-8") as out:
                out.write(f"\n# {name}: {command}\n")
            ok = run(shell(command), log, max(1.0, deadline - began)) == 0
            if not ok:
                with open(log, "rb") as f:
                    f.seek(before)
                    tail = f.read().decode("utf-8", errors="replace").splitlines()[-40:]
                print("\n".join("  | " + line for line in tail))
        seconds = round(time.monotonic() - began, 1)
        results.append({"stage": name, "ok": ok, "seconds": seconds})
        print(f"  {'[ok] ' if ok else '[ERR]'} {name} ({seconds}s)", flush=True)
        if not ok and (command is None or not args.keep_going):
            break
    passed = all(r["ok"] for r in results)
    (OUT / "latest.json").write_text(json.dumps({"passed": passed, "log": log.name, "stages": results}, indent=1),
                                     encoding="utf-8")
    print(f"\n{'PASSED' if passed else 'FAILED'}  log: {log}")
    return 0 if passed else 1


if __name__ == "__main__":
    sys.exit(main())
