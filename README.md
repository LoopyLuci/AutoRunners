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

- `td-linux` (TransferDaemon): 2 slots x 4 vCPU (0-7) in the `td-ci` WSL VM, 2560 MB cap each.
- `smn-linux` (SmartMoneyNinja): 1 slot x 4 vCPU (8-11) in `td-ci`, 2560 MB cap (CodeQL held to 2048 MB).
- `td-win` (TransferDaemon): 1 slot x 4 host CPUs (12-15), 8 GB job limit.
- `smn-win` (SmartMoneyNinja): 1 slot x 4 host CPUs (16-19), 8 GB job limit, Python 3.12 first on PATH.

Thread counts per slot are guaranteed minimums. With `[allocation] mode = "dynamic"` (the default) a slot running a
job also borrows the threads of idle slots on the same platform, shared by pool `priority`; `mode = "static"` keeps
every slot on its own fixed CPUs. Details in `docs/THREADS.md`.
- Total: 20 threads / 24064 MB of limits, inside the 20-thread / 24576 MB budget.
- DevPlat repos (`forge = "devplat"`) can have pools of their own; see "Forges: GitHub and DevPlat".

A pool in **probe** mode registers with only the `autorunners-probe` label plus
its own name, so smoke jobs can target it by name while no real workflow job can
land. Flip a pool to **live** (`autorunners pool_set --pool td-linux --mode live`)
only after smoke and recovery tests pass; live registration adds the `autorunners`
label, the host name, the runner name and the pool's configured labels (`wsl` /
`msvc`). Both pools on this host were flipped to live on 2026-12-07 after the
smoke, recovery and interface suites passed (see `docs/PROGRESS.md`).

## Fleet of hosts

One machine can hand CI to another. Every host runs its **own** `autorunnersd` (runners must run where the work
happens); a host lists the others as `[[remote]]` and reaches each one over an `ssh -N -L` tunnel to its loopback API
(no firewall rule on either machine). The local daemon then shows every host in `status` (`remotes`), the `fleet`
operation, the GUI **Fleet** page (F10), REST, MCP and the CLI; accepts `host=<name>` on **every** operation to run it on
that host (`autorunners pause --host vega-box --pool tdx-win`); merges `status`/`jobs`/`events` with `host=all`; and moves a
pool between hosts with `pool_move` (checked on the target first, rolled back if it refuses, never cancels a running job).
An unreachable remote shows as unreachable with its last-known numbers and never blocks the local fleet. Design, config and
operations: [`docs/MULTI-HOST.md`](docs/MULTI-HOST.md). `scripts/wsl-ci-bootstrap.sh` prepares a fresh Ubuntu WSL distro as a
confined CI distro on a new host.

Current hosts (2026-12-09): `shivati` (this PC, 16 threads) and `vega-box` (8 threads / 16 GB budget: `td-linux`,
`tdx-linux`, `tdx-win`, staged and health-checked; they register as soon as `gh` is logged in on that machine).

## Rust toolchains in slots

Slots on one platform share the installed toolchains, but each has its own rustup home. Actions such as
`dtolnay/rust-toolchain` run `rustup default <toolchain>`, which writes into `RUSTUP_HOME`: with one shared home, a job
changes the toolchain of every job running beside it.

| | Shared home (`provision` fills it) | A slot's own home (its jobs' `RUSTUP_HOME`) |
| --- | --- | --- |
| Windows | `<base>\rust\rustup` | `<base>\rust\rustup-slots\<runner name>` |
| WSL | `/home/<user>/.rustup` | `<base>/rustup-slots/<runner name>` |

`<base>` is the parent of the pool's `root`. A slot's home links `toolchains` and `update-hashes` to the shared one
(junctions on Windows, symlinks in WSL), so nothing is downloaded or stored twice. Before every job its `settings.toml`
is reset to the shared one with default `stable` and no directory overrides. A pool that sets `RUSTUP_HOME` in its `env`
keeps that value and gets none of this.

Still shared: the toolchains themselves. AutoRunners does not serialise two jobs that install or update the same
toolchain at the same moment.

## Cargo homes in slots

Each slot also has its own cargo home, as its jobs' `CARGO_HOME`, with its `bin` on `PATH`. The post step of
`Swatinem/rust-cache` deletes crate sources and the files that were in `bin` before the job: in a shared home, one job
deletes what another is building with.

| | Shared home (`provision` fills it) | A slot's own home (its jobs' `CARGO_HOME`) |
| --- | --- | --- |
| Windows | `<base>\rust\cargo` | `<base>\rust\cargo-slots\<runner name>` |
| WSL | `/home/<user>/.cargo` | `<base>/cargo-slots/<runner name>` |

Before every job, `bin`, cargo's install records, its config and any credentials are reset to those of the shared home.
So tools `provision` preinstalls are there for every job, and one a job installs itself is gone for the next (the cache
action can bring it back). `registry` and `git` stay with the slot, so each slot downloads crates for itself. A pool
that sets `CARGO_HOME` in its `env` keeps that value and gets none of this.

On Windows the slot's `bin` gets a copy of `rustup.exe`, and rustup's proxies (`cargo.exe`, `rustc.exe`, ...) are hard
links to that copy. The daemon is not elevated, so it cannot count on making symlinks. rust-cache deletes hard links
as it does any file; the next job gets them again.

A pool that sets `PATH` in its `env` replaces the whole `PATH`, the cargo `bin` included. If its jobs or its health
check need Rust, list the slot's `bin` there; that works only for a pool with one slot, because every slot of a pool gets
the same `PATH`. The Windows health check looks for `rustup`, `rustc` and `cargo` on the slot's `PATH` only, as a job
does, and fails without them.

## What runs as root in a WSL distro

All slots of a distro run their jobs as one user, so a job can write, replace or symlink anything in a slot directory or
in that user's home. Root does no file work there:

- `slot.sh prepare`, `health`, `config` and `sccache-stats` hand over to the slot user before they touch a file, and
  `run` drops to it inside the scope.
- `health` gets the slot environment from the supervisor, never from the slot's `.env`.
- `provision.sh` does everything under the user's home in `sudo -u` blocks. The rustup primer self-heal runs as the
  slot user.

This protects root. It does not separate jobs from each other: they share the user, its toolchains, the `~/.cargo` that
slots copy from, the runner packages and each other's slot directories, so a job can affect later jobs, including other
repositories'.

Upgrading: earlier versions could leave a pool folder (`<base>/<pool>`) owned by root. Its existing slots keep working,
but a new slot cannot be made in it. Hand it over once, with the pools paused:

```powershell
wsl -d td-ci -u root --exec chown -h gh-runner:gh-runner /home/gh-runner/ar/<pool>
```

## Components

| Crate | Binary | What it is |
| --- | --- | --- |
| `crates/ar-core` | — | Config + validation, the operations registry (34 ops), failure classification, API client, MCP tool mapping |
| `crates/ar-daemon` | `autorunnersd.exe` | The supervisor service: slot lifecycle, health gates, job tracking, recovery scans, sleep/wake handling, HTTP interfaces |
| `crates/ar-cli` | `autorunners.exe` | CLI for every operation (`--json` output), MCP stdio server (`autorunners mcp`), Agent Client Protocol agent (`autorunners acp`) |
| `apps/desktop/autorunners-gui` | `autorunners-gui.exe` | Native egui desktop GUI (no webview): fleet dashboard + diagnostics, pools, jobs, events, operations, interfaces, settings and config against the local service |

Installed layout: binaries in `%LOCALAPPDATA%\Programs\AutoRunners\`, runtime state
(token, discovered endpoint, logs) in `%LOCALAPPDATA%\AutoRunners\`. Logs are the
daily-rolling daemon log plus one log per slot under `logs\slots\`. The config file
is `config\autorunners.toml` in this repo by default (override with
`AUTORUNNERS_CONFIG` or `autorunnersd --config <path>`; a `config-path` file in the
data dir takes precedence over the default).

## ComputeFabric

AutoRunners can register itself with the local ComputeFabric node (`cfd`) as a process service named `autorunners`.
It is off by default and changes nothing about how runners work.

```toml
[fabric]
enabled = false
url = "http://127.0.0.1:7878"            # the node's API
token_file = 'C:\ProgramData\AutoRunners\cf.token'   # optional; read on every call, never logged
# node = "workstation"                    # optional: pin the service to this node
# program = 'C:	oolsutorunnersd.exe'   # optional: defaults to this daemon's own executable
```

When enabled the daemon calls `services.create {spec, start: false}` once (it lists the node's services first and
skips the call when `autorunners` already exists), then re-reads the service every minute (every 30 s while the node
cannot be reached) and reports it. The service is created **stopped**: starting it would run a second daemon next to
this one. Its spec is `runtime.process` with the daemon's executable and `--config <this config>`, restart
`on_failure`, port and TCP health probe on the `interfaces.bind` port.

The program must be listed in the node's `worker.programs` (or `worker.exec_allow`) before the node will start the
service; registration itself does not need that.

Status: `autorunners status` shows a `computefabric:` line, `autorunners fabric` (or the `fabric` op over REST, MCP and
A2A) returns the full record (`registered`, `service_state`, `reachable`, `last_ok`, `last_error`), and the same appears
as `fabric` in `status`. The GUI's **Settings** page has the on/off control, node url and token file. `fabric_set`
changes them (`enabled`, `url`, `token_file`, `node`, `program`) and takes effect at once.

## Forges: GitHub and DevPlat

Each `[[repo]]` lives on one forge: `forge = "github"` (the default; runners register through the `gh` login) or
`forge = "devplat"`. A pool belongs to a repo and follows its forge. Slots, health gates, the thread/RAM budget (job
object or systemd scope), sleep/wake handling, slot logs and the job list work the same on both.

A DevPlat slot never registers anywhere. Its life is one ephemeral job: clean, health check, then

    devplat runner --claim --server <url> --pool <pool> --credential-file <file> --name <slot> [--labels <pool labels>] --once

The runner claims one job of the DevPlat runner pool with the pool credential, runs it and reports the result.
If nothing is waiting it ends at once and the slot asks again a few seconds later. Failures are read back from
DevPlat's REST API (`GET /api/v1/pools/<pool>/jobs`) and classified by the same classifier as GitHub jobs: the
runner's finish `reason` (`infra` or `real`) decides, a job AutoRunners itself stopped (sleep, pause, shutdown)
counts as infrastructure, and a real failure is never re-run. DevPlat requeues infrastructure failures itself
(its `ci_infra_retries` setting), so AutoRunners does not call a re-run for DevPlat jobs.

```toml
[host]
name = "workstation"
runner_version = "2.338.2"
devplat_windows = 'C:\tools\devplat.exe'      # full path of the devplat executable for Windows pools
devplat_wsl = "/usr/local/bin/devplat"        # ... and inside the WSL distro for WSL pools

[[repo]]
slug = "devplat-main"                         # any short id; used in pool config, logs and the job list
forge = "devplat"
url = "https://devplat.example"
credential_file = 'C:\ProgramData\AutoRunners\devplat-farm.cred'   # holds the pool credential; never logged
pool = "farm"                                 # the runner pool's name on the DevPlat server

[[pool]]
id = "dp-win"
repo = "devplat-main"
platform = "windows"
mode = "live"
count = 2
threads_per_runner = 4
memory_mb_per_runner = 4096
root = 'C:\ar\dp-win'
labels = ["windows"]                          # must be labels the DevPlat pool has; omit for all of its labels
sccache = false
```

Create the pool on the DevPlat side with `devplat admin pool create farm --labels windows,linux` (the credential is
printed once; put it in the file). A pipeline job asks for the pool with `runner: pool:farm`. For WSL pools the
credential file may be a Windows path; it is passed to the runner as `/mnt/<drive>/...`. After updating AutoRunners,
reinstall the WSL helper script (`provision`, or restart the service) so `slot.sh` supports DevPlat slots.
GitHub-only operations (`github_runners`, `unregister_stale`, `provision`'s runner download) do not apply to DevPlat
repos. DevPlat's own job list is the source of truth when a stopped job's runner goes silent: DevPlat requeues it.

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
