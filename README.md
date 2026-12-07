# AutoRunners

Supervisor for ephemeral, self-hosted GitHub Actions runners on one Windows host.
AutoRunners owns a small fleet of runner "slots" — Windows slots under
`C:\ar\td-win\<n>` and WSL2 slots inside the `td-ci` distro — health-gates each
slot before it registers with GitHub, enforces a hard thread/memory budget across
the whole fleet, tracks every job, and automatically re-runs jobs that failed for
infrastructure reasons (but never real failures). It survives sleep/wake and
reboots: slots stop on suspend, re-check and re-register on resume, and scheduled
tasks restart the supervisor at logon and after a service kill.

Current fleet (see `config/autorunners.toml` and `docs/THREADS.md` for the layout
rationale and measurements):

- `td-linux`: 3 slots x 4 vCPU in the `td-ci` WSL VM, 2560 MB cap each.
- `td-win`: 2 slots x 4 host CPUs (12-19), 8 GB job limit each.
- Total: 20 threads / 24064 MB of limits, inside the 20-thread / 24576 MB budget.

A pool in **probe** mode registers with only the `autorunners-probe` label plus
its own name, so smoke jobs can target it by name while no real workflow job can
land. Flip a pool to **live** (`autorunners pool_set --pool td-linux --mode live`)
only after smoke and recovery tests pass; live registration adds the `autorunners`
label, the host name, the runner name and the pool's configured labels (`wsl` /
`msvc`). Both pools on this host were flipped to live on 2026-12-07 after the
smoke, recovery and interface suites passed (see `docs/PROGRESS.md`).

## Components

| Crate | Binary | What it is |
| --- | --- | --- |
| `crates/ar-core` | — | Config + validation, the operations registry (32 ops), failure classification, API client, MCP tool mapping |
| `crates/ar-daemon` | `autorunnersd.exe` | The supervisor service: slot lifecycle, health gates, job tracking, recovery scans, sleep/wake handling, HTTP interfaces |
| `crates/ar-cli` | `autorunners.exe` | CLI for every operation (`--json` output), MCP stdio server (`autorunners mcp`), Agent Client Protocol agent (`autorunners acp`) |
| `apps/desktop/autorunners-gui` | `autorunners-gui.exe` | Native egui desktop GUI (no webview): fleet dashboard + diagnostics, pools, jobs, events, operations, interfaces, settings and config against the local service |

Installed layout: binaries in `%LOCALAPPDATA%\Programs\AutoRunners\`, runtime state
(token, discovered endpoint, logs) in `%LOCALAPPDATA%\AutoRunners\`. Logs are the
daily-rolling daemon log plus one log per slot under `logs\slots\`. The config file
is `config\autorunners.toml` in this repo by default (override with
`AUTORUNNERS_CONFIG` or `autorunnersd --config <path>`; a `config-path` file in the
data dir takes precedence over the default).

## Interfaces

Every interface is the same operations dispatcher (`exec::execute`) wearing a
different transport; destructive operations (`stop`, `pool_remove`, `repo_remove`,
`unregister_stale`, `token_rotate`) refuse to run without explicit confirmation
(`confirm=true` over HTTP, `--yes` on the CLI) on every surface.

- REST: `http://127.0.0.1:47800/api/v1/...`, one route per operation, generated
  from the ops registry; spec at `/openapi.json` (OpenAPI 3.1). `POST /api/v1/ops`
  runs any operation by name.
- SSE: `GET /api/v1/stream` — supervisor `event`s plus 2 s `telemetry` frames.
- CLI: `autorunners <op> [--param value ...] [--json]`.
- MCP: stdio via `autorunners mcp` (32 tools, destructive tools annotated), and
  streamable HTTP at `/mcp`.
- A2A: JSON-RPC at `/a2a`, agent card at `/.well-known/agent-card.json`.
- Agent Communication Protocol (BeeAI REST): `/acp/...` agents/runs/events.
- Agent Client Protocol (editor agents): `autorunners acp` over stdio.

Authentication is a bearer token in `%LOCALAPPDATA%\AutoRunners\api-token`
(read by the CLI, GUI and test clients; never printed). The bind address is
loopback only (`127.0.0.1:47800`).

## Quick start

```powershell
cd C:\Projects\AutoRunners
cargo build --release -j 8
cargo test --workspace
pwsh -File scripts\deploy.ps1 -NoBuild   # install + (re)start the service, detached
autorunners status --json                # slots, health, jobs, telemetry
autorunners autostart --install true     # logon + wake scheduled tasks
```

Handy operations: `status`, `telemetry`, `health-check`, `pause` / `resume`,
`pool_set --mode live|probe`, `jobs`, `events`, `logs`, `recovery_scan`,
`rerun_infra --repo <owner/name> --run <run-id> --dry_run true`,
`github_runners`, `simulate_suspend` / `simulate_resume`. Run
`autorunners help` for the full list with parameter schemas.

## Build, test, deploy

```powershell
cargo test --workspace                                   # 25 unit tests in ar-core
pwsh -File tests\clients\run_all.ps1                     # live interface suite (47 checks)
pwsh -File scripts\deploy.ps1                            # build + install + restart service
```

`tests/clients/run_all.ps1` runs real SDK clients against the running service and
needs `C:\ar\pytest-venv` (a2a-sdk, acp-sdk, mcp) and `C:\ar\acpclient-venv`
(agent-client-protocol). `deploy.ps1` builds the workspace, copies
`autorunnersd.exe`, `autorunners.exe` (and `autorunners-gui.exe` when built) to
`%LOCALAPPDATA%\Programs\AutoRunners\`, and starts the service detached via WMI so
closing the terminal cannot kill it. Restarting the service re-registers idle slots;
pause first if a job is running (it would be killed and auto re-run as infra).

The smoke/recovery workflow lives only on the `autorunners/smoke` branch of
`LoopyLuci/TransferDaemon` (source: `smoke/autorunners-smoke.yml`); it targets
probe-mode runners by name and is never merged to `main`.

## State and history

`docs/PROGRESS.md` is the dated build/verification log (sleep/wake survival,
smoke runs, recovery tests, interface suite). `docs/THREADS.md` records the thread
budget measurements. Known cosmetic issue: the Python MCP-HTTP/A2A test clients
print an asyncio `ConnectionResetError` at teardown; all checks pass.
