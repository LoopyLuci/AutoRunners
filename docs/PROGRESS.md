# AutoRunners progress log

Times are America/New_York (ET).

## State as of 2026-12-07 02:20 ET
- Daemon: %LOCALAPPDATA%\Programs\AutoRunners\autorunnersd.exe (started via WMI so tool shells can't kill it).
- Layout (measured, see THREADS.md): td-linux 3 slots x 4 vCPU (0-3, 4-7, 8-11 in td-ci WSL VM, 2560 MB cap each),
  td-win 2 slots x 4 host CPUs (12-15, 16-19, 8 GB job limit each) = 20 threads.
- WearableAI: all workflows use GitHub-hosted runners (no `self-hosted` runs-on) -> no pool (a runner would never get a job).
- Mode: probe (labels autorunners-probe + runner name only; no real jobs can land).
- Smoke workflow: branch autorunners/smoke on LoopyLuci/TransferDaemon (never main).

## Done
- Windows smoke run 47768135792: windows(1) on ar-shivati-td-win-1 and windows(2) on win-2 succeeded (06:59-07:00Z).
  Evidence: Git Bash, affinity 0xF000/0xF0000 BelowNormal, CARGO_BUILD_JOBS=4, NUMBER_OF_PROCESSORS=4, real release build, sccache 0.21.0.
- Stale TD registrations SHIVATI-td-linux-1..3, SHIVATI-td-win-1..2 unregistered (were offline). Backups:
  C:\ci\_backup-before-autorunners-20261207 (runner configs, task XML) and td-ci /root/backup-before-autorunners.tgz.
  Old dirs C:\ci\win and /home/gh-runner/runner-* left in place. Old tasks left Disabled.
- Per-pool pause persists across restarts (paused-pools file). Host-disk health check for WSL vhdx drive.
- sccache port ranges validated for overlap (td-win moved to 4250).
- Interfaces code: ar-core agent.rs (prompt -> op), mcp.rs (rmcp 3.12), daemon agents.rs (/mcp, /a2a + agent card, /acp),
  CLI `autorunners mcp` (stdio) and `autorunners acp` (agent-client-protocol 5.6). Builds on Shivati; NOT yet tested with clients.

## Benchmarks (td-ci, pinned, cold)
- relay build: N=2 61.8s, 3 44.9s, 4 36.4s, 6 30.4s, 8 26.7s, 12 25.1s.
- full `cargo test --workspace --all-features --no-run`: N=3 1272s (contaminated by a concurrent Windows build), N=4 882s;
  anon memory peak at N=4 2138 MB; target dir ~14 GB.

## 02:35 ET checkpoint (before Shivati sleeps at about 02:40)
Runner state: all 5 slots online and idle on GitHub, probe mode (labels autorunners-probe + their name only, so no real job can land):
ar-shivati-td-linux-1/2/3 (vCPU 0-3/4-7/8-11, 2560 MB) and ar-shivati-td-win-1/2 (CPUs 12-15/16-19, 8 GB). Threads 20/20.
The daemon running is the 02:18 build. It does NOT have the lossy-reader fix or the apt-lock classifier pattern yet; those are in source, not built or deployed.

Smoke run 47771707998 (branch autorunners/smoke):
- linux(3), windows(1) and windows(2) succeeded.
- linux(1) and linux(2) failed with "Could not get lock /var/lib/apt/lists/lock".
  Fixed in td-ci: apt flock wrapper at /usr/local/sbin/apt-get, sudoers.d/autorunners-apt, and DPkg::Lock::Timeout.
  The fix was verified with 3 concurrent `sudo apt-get update` calls. Those 2 jobs have NOT been re-run yet.

Bug found and fixed in source only: the Windows listener writes OEM bytes ("√"), so the strict UTF-8 line reader stopped.
Windows job markers were therefore missed, and the job records are missing. Fix: lossy_lines() in daemon.rs. Not built yet.

Sleep/wake:
- In-process code: the suspend/resume callback, clock-jump watchdog and wake debounce are in the running daemon.
  The daemon logged "listening for Windows suspend/resume notifications". It is NOT tested with simulate_suspend/simulate_resume or a real sleep.
- "AutoRunners Wake" and "AutoRunners Service" tasks are NOT installed (the autostart op exists but was never run).
  So after a reboot or logon the daemon does not auto-start. After plain sleep/wake the process survives and its resume handler should
  restart the slots (untested).

## Next (exact)
1. `cd C:\Projects\AutoRunners; cargo build --release -j 8; cargo test`, then `powershell -File scripts\deploy.ps1 -NoBuild`.
2. Re-run linux(1) and linux(2) of run 47771707998: `autorunners rerun_infra --repo LoopyLuci/TransferDaemon --run 47771707998 --dry_run true`.
   It should classify both as infra (apt lock). Then run it for real. Or push a new commit to autorunners/smoke.
   Confirm all 5 runners have a passing smoke job. linux-3, win-1 and win-2 already passed.
3. Run `autorunners autostart --install true`, then verify both scheduled tasks.
4. Test simulate_suspend/simulate_resume and the wake task (`autorunners power resume`), the [recovery-test] commit, and the gate negative test.
5. Test the interfaces with real clients in C:\ar\pytest-venv: a2a-sdk 1.4, acp-sdk 1.0.3, mcp 2.3, and the agent-client-protocol example client.
6. Tauri GUI (apps/desktop), README, docs/THREADS.md, final report.
7. Decide the live switch: `pool_set --mode live` per pool. That lets real TD jobs, including PR #14 jobs, land, so it needs the user's OK.

## Next (original list)
1. Linux slots health + smoke on all 5 runners (push updated workflow, matrix 1-3).
2. Recovery test ([recovery-test] commit), simulated suspend/resume, gate negative test, autostart install.
3. Test MCP (python mcp 2.3), A2A (a2a-sdk 1.4), ACP comm (acp-sdk 1.0.3), Agent Client Protocol (official crate client example).
4. Tauri GUI.
