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

## 2026-12-07 09:07 ET - Step 0: state after the real overnight sleep (no scheduled tasks installed)
- Sleep: Kernel-Power 42 at 02:36:35 ET; daemon logged "going to sleep (Windows PBT_APMSUSPEND): pausing every slot" at 02:36:27 ET.
- Wake: Power-Troubleshooter 1 at 09:05:45 ET. Daemon pid 197024 (started 02:23:49 ET) survived; no reboot (last boot Dec 3).
  Clock-jump watchdog fired first ("clock jumped 23340s"), then two PBT_APMRESUME signals were ignored (debounce), and
  "network is back; slots resuming" was logged at 09:06:01 ET.
- Linux slots: re-registered after wake as runners 348/350/349 (linux-1/2/3), online, health pass.
- Windows slots: NOT restarted on wake. Listeners started at 02:26:40-41 ET are still running; registrations 345/346 are
  still online. Cause: the strict UTF-8 reader error dropped run_once into a bare child.wait(), so it stopped watching the
  generation/desired channels (the same bug as the missed job completion). The lossy_lines fix also fixes this.
- API http://127.0.0.1:47800/api/v1/ping OK. WSL: td-ci Running, smn-runner Running.
- GitHub (TransferDaemon): 348 linux-1, 350 linux-2, 349 linux-3, 345 win-1, 346 win-2, all online and not busy.

## 09:15 ET - Step 1: build + deploy the pending fixes
- cargo build --release + cargo test on Shivati: build rc=0, 25/25 ar-core tests pass (includes apt_lock_race_is_infra).
- Deployed 09:08 ET (pid 193360). Verified: the lossy reader now captures Windows listener output (slot log shows
  "Connected to GitHub" lines, which were blank before).
- Verified: `rerun_infra --dry_run true` on run 47771707998 classifies linux (1) job 146469453594 and linux (2) job 146469453828
  as infra: "apt lock held by another runner slot".
- Found after the restart: win-1 reused registration 345 (`--replace` keeps the id). GitHub still held the session of the killed
  listener: "A session for this runner already exists", retrying every 30 s, shown offline. It cleared on its own after about 3-4 min.
  Fix: if this conflict lasts more than 120 s with no job, the slot kills the listener, deletes the registration and
  registers again. Built OK; deploying at about 09:15 ET (the restart also serves as the test).
- Verified the self-heal: the 09:12:17 ET deploy (pid 210468) recreated the conflict on both Windows slots. At 09:14:28 ET the daemon logged
  "GitHub still held the previous session for runner 345/346; unregistered it and registering again".
  The slots re-registered as 351 (win-1) and 352 (win-2), both online. All 5 runners were online at 09:15 ET.

## 09:26 ET - Step 2: smoke on all 5 runners
- Run 47771707998 attempt 2 (rerun_infra): conclusion success. linux (2) job 146700171777 and linux (1) job 146700172273 passed
  (09:15:59-09:17:11 ET). windows (1), windows (2), linux (3) had passed in attempt 1.
- Fresh run 47840306870 (commit b7c09dd on autorunners/smoke, not main): all 5 jobs success, 09:18:28-09:19:22 ET
  (146701901701 linux-1, 146701901687 linux-2, 146701901851 linux-3, 146701901131 win-1, 146701901939 win-2).
  The daemon now records Windows completions ("job 'windows (1)' finished: Succeeded", 53.9 s / 53.5 s).
  sccache hit rate (warm): linux 100 / 100 / 97.04 %, windows 99.22 / 99.22 %.

## 09:26 ET - Step 3: autostart
- First `autorunners autostart --install true` failed: "schtasks AutoRunners Service: ERROR: Access is denied."
  Cause (verified with a hand-made probe task): a LogonTrigger with no UserId means "any user logs on", which needs admin.
  The same XML with <UserId>SHIVATI\Luci</UserId> in the trigger was created without elevation (rc=0) and deleted.
- Fix: the LogonTrigger now carries the user's id. The Wake task now runs `autorunnersd.exe --wake` (GUI subsystem, no
  console flash): it tells a running supervisor to resume, or becomes the supervisor if none is running.
- Build rc=0, 25/25 tests; deployed 09:22:47 ET (pid 89272). `autostart --install true`: both installed, status Ready.
  - "AutoRunners Service": LogonTrigger(SHIVATI\Luci) + TimeTrigger every PT5M from 09:24:18; action autorunnersd.exe;
    RestartOnFailure PT1M x999, MultipleInstances IgnoreNew, ExecutionTimeLimit PT0S, Interactive only, run as Luci.
  - "AutoRunners Wake": EventTrigger System / Microsoft-Windows-Power-Troubleshooter EventID 1, delay PT10S;
    action autorunnersd.exe --wake; same settings.
- After the deploy the Windows slots registered as 358/359 but showed "A session for this runner already exists" for ~3 min,
  then came online (09:25:54 ET: 357/355/356/358/359 all online).

## 09:42 ET - Step 4: recovery tests (all passed)
- Simulated sleep/wake through the real wake path: `simulate-suspend` at 09:26:30 ET -> all 5 slots "suspended", every AutoRunners
  listener stopped, GitHub registrations count=0. `schtasks /Run /TN "AutoRunners Wake"` at 09:26:48 (Last Result 0) ->
  "woke up (Windows wake event (Power-Troubleshooter 1) via the AutoRunners Wake task)", "network is back" 09:26:49; all 5 passed
  full health and re-registered (360-364), online. A real sleep/wake was NOT triggered for this test (the 02:36-09:05 one is step 0).
- Kill a runner: killed win-1 Runner.Listener (pid 212212) 09:28:24 and linux-1 listener (48669) 09:28:25. Daemon logged
  "listener exited without finishing a job", quick health passed, re-registered as 366 (win-1, +8 s) and 365 (linux-1, +4 s).
- Kill the service: Stop-Process autorunnersd (pid 89272) 09:29:48. Windows listeners died with it; the 3 WSL listeners kept
  running (no job could reach them: probe labels). Task Scheduler (parent svchost) started pid 214860 at 09:34:18 via the
  5-minute trigger (4 min 30 s later). It unregistered stale win registrations 363/366, replaced the WSL listeners and all 5 were
  online at 09:34:28 (365/362/360/367/368). Recovery time is bounded by the 5-min trigger (RestartOnFailure does not fire for a killed
  process that the task did not start).
- Health gate negative: made /home/gh-runner/ar/td-linux/3/_work/.ar-w immutable (chattr +i) and cycled linux-3's listener.
  09:35:14 "health check FAILED, slot quarantined (takes no jobs): workdir: ... not writable"; its registration disappeared from GitHub.
  Smoke run 47843792371 (4707c7f): linux (1)/(2), windows (1)/(2) passed, linux (3) job 146714072394 stayed queued 09:35:52-09:38:16.
  Restored (chattr -i, rm) + `health-check --slot ar-shivati-td-linux-3`: passed, registered as 373, took the queued job,
  Succeeded 09:38:45; run conclusion success.
- Infra vs real failure: [recovery-test] run 47844416957 (aa1ba67): infra-sim (146716271627) and real-fail (146716271169) failed.
  The daemon's 60 s scan re-ran only infra-sim at 09:39:53 ("single job re-run (real failures in this run are left alone)";
  attempt 2 of max 3) -> 146716864990 success. real-fail was not re-run.

## 2026-12-07 11:12 ET - Step 5: interface client tests (all passed)
- Real SDK clients against the running service (daemon built 09:47 ET, pid 78272): CLI+REST 13/13, MCP stdio+HTTP
  15/15, A2A 7/7, Agent Communication Protocol (acp-sdk) 8/8, Agent Client Protocol (example client) 4/4 — 47/47.
  Suite: tests/clients/run_all.ps1 (C:\ar\pytest-venv: a2a-sdk 1.4, acp-sdk 1.0.3, mcp 2.3;
  C:\ar\acpclient-venv: agent-client-protocol). Every destructive op without confirm/--yes is refused on every surface.
- Fixes made while landing Step 5: agents.rs ACP create now parses the raw request body (acp-sdk posts JSON without an
  application/json content-type, so the Json extractor never matched); telemetry.rs sccache stats probes moved out of
  the 2 s sampler into their own 30 s task (each probe is a wsl.exe/process call up to 20 s and was delaying the
  telemetry SSE stream); test assertions aligned to the real enums/events (acp status, run.completed, stop refusal).
- cargo test --workspace: 25/25 ar-core tests pass, 0 in ar-cli/ar-daemon.
- Runner registrations after the 09:47 ET redeploy: win-1 380, win-2 381, linux-3 382, linux-1 383, linux-2 384 —
  all online, idle, probe labels. __pycache__ is now gitignored.
- Cosmetic: the Python MCP-HTTP and A2A test clients print an asyncio ConnectionResetError at teardown (the service
  closes the session socket); every check still passes.

## 2026-12-07 11:19 ET - Step 6: Tauri GUI + docs
- apps/desktop: Tauri 2 GUI (autorunners-gui, workspace member). Rust commands proxy the ops dispatcher via
  ar-core Client::discover (endpoint + token re-read per call; the token never enters the webview). Frontend is
  vanilla HTML/CSS/JS in apps/desktop/src: slot fleet table, telemetry cards + thread-budget bar + per-pool
  sccache stats, pool cards (start/pause/resume/quick health check; mode probe/live behind a per-pool confirm),
  GitHub registrations, recent jobs, events with kind filter, operations (recovery scan, rerun-infra dry-run/run,
  simulate sleep/wake and stop-now behind confirms, autostart install), interfaces list, config viewer. Polls
  status every 2 s and secondary panels every 10 s; the status pill only ever reads Ready/Starting...
- Verified: cargo check + cargo test --workspace green (25 ar-core tests; GUI crate compiles, 0 tests);
  `cargo build --release -p autorunners-gui` rc=0 (12,212,736 bytes). Installed to
  %LOCALAPPDATA%\Programs\AutoRunners\autorunners-gui.exe and target\release\autorunners-gui.exe. Launched
  (pid 212276): window "AutoRunners" responding; screenshot shows all 5 slots idle/probe/health Pass with
  runner ids 380-384 and the telemetry panel populated with live values.
- `node --check apps/desktop/src/main.js` OK; every frontend invoke name matches a Rust command fn exactly
  (daemon_ping, get_status, get_config, get_interfaces, get_events, get_jobs, get_github_runners, get_logs,
  get_telemetry, run_op).
- README.md and docs/THREADS.md written from the verified config and benchmarks (20-thread budget split,
  per-platform enforcement, sccache port ownership, N-scaling table).
- scripts/deploy.ps1 now locates autorunners-gui.exe in target\release, apps\desktop\src-tauri\target\release,
  or $CARGO_TARGET_DIR\release (first found) and installs it next to the daemon and CLI.
- Cargo.lock grew by the Tauri dependency tree (tauri 2.13).

## 2026-12-07 11:23 ET - Live switch; Steps 0-6 complete
- With the user's approval to proceed with all remaining tasks, both pools flipped probe -> live via
  `pool_set` at 11:21 ET. td-linux re-registered as 387/388/389 and td-win as 385/386 with labels
  [autorunners, shivati, <runner name>, wsl|msvc]; GitHub shows all 5 online/not busy with the self-hosted
  and OS/arch default labels added. The old probe registrations (380-384) were replaced.
- config/autorunners.toml: the daemon's save rewrote the file (serde defaults made explicit: enabled=true,
  env={}; inline comments dropped). The commented repo version was restored with mode=live as the only
  change; a tomllib comparison against the daemon-saved file differs only by those explicit defaults, which
  serde supplies on load — the restored file is load-equivalent.
- Final verified state: supervisor running since 14:47:50Z (the 09:47 ET build), 20/20 threads allocated,
  all slots idle/health-pass/live. GUI installed at %LOCALAPPDATA%\Programs\AutoRunners\autorunners-gui.exe.
- Deliberately left open: no git remote yet (local-only repo); the Tauri installer bundle (`cargo tauri build`
  in apps/desktop) was not built — deploy.ps1 installs the exe; sccache telemetry reads 0 requests until the
  first live jobs run (last reset at the 09:51 ET restart).

## 2026-12-07 11:40 ET - Post-handover: GitHub remote, installer bundles, first live job
- GitHub remote created: https://github.com/LoopyLuci/AutoRunners (public, matching TransferDaemon; Apache-2.0
  LICENSE added in 0efe2f7 before the first push). Pre-push audits clean: no tracked build artifacts or
  secret-like filenames/content, no blobs over 50 MB. Remote main verified equal to local HEAD via ls-remote.
  Topics: github-actions, rust, self-hosted-runners, tauri, windows, wsl2.
- Installer bundles built with `cargo tauri build` (CARGO_TARGET_DIR=repo target):
  target\release\bundle\nsis\AutoRunners_0.1.0_x64-setup.exe (2,969,344 B, sha256 091ff135e3d97267a339846fcf254
  fb2b9c0c120fb529b41e19a7504d5c2e850) and target\release\bundle\msi\AutoRunners_0.1.0_x64_en-US.msi
  (4,255,744 B, sha256 0c3b31756183220fecf2cfffc546e3359e1c7a0ac05ffaef86de1908e4de07eb); copies in
  apps\desktop\dist\ (gitignored). NSIS lifecycle verified: silent install to
  %LOCALAPPDATA%\AutoRunners\autorunners-gui.exe, launched (window "AutoRunners", responding), silent
  uninstall removed the exe and uninstaller and left api-token/daemon.json/logs intact (daemon ping OK after).
  The MSI is verified by build + hash only (not installed). Wart: the per-user NSIS install dir is the
  product-name folder %LOCALAPPDATA%\AutoRunners — the same folder as daemon runtime state. Uninstall proved
  non-destructive, but the deploy.ps1 copy under %LOCALAPPDATA%\Programs\AutoRunners remains the primary path.
- First live job: 16:38:27Z td-linux-2 ran 'core files match Transferd main' -> Succeeded at 16:38:38Z
  (jobs_done=2). It compiled nothing (11 s consistency check), so sccache telemetry legitimately still reads
  0 requests; the counters will move on the first build job. td-linux-2 has since re-registered (GitHub id 390).

## 2026-12-07 11:48 ET - CI + format/clippy gates; v0.1.0 next
- Whole workspace rustfmt-formatted (22 files, whitespace only) and 8 clippy lints fixed
  (items_after_test_module, unnecessary_cast, 4x print_literal, useless_format, manual_is_multiple_of).
  Gates green locally: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo test --workspace` (25 passed).
- .github/workflows/ci.yml: windows-latest job running the same three gates on push/PR to main.
- Next: watch the first CI run green on this commit, rebuild the bundles from the formatted tree, tag
  v0.1.0 and publish the GitHub Release with the NSIS+MSI assets.

## 2026-12-07 12:03 ET - CI green, v0.1.0 released, host redeployed to v0.1.0 binaries
- First CI run on e1c11a8: success (run 47871013659, fmt+clippy+test on windows-latest).
- Bundles rebuilt from the formatted tree; tag v0.1.0 pushed at e1c11a8 only after CI went green.
  Release https://github.com/LoopyLuci/AutoRunners/releases/tag/v0.1.0 carries the NSIS setup
  (sha256 2c7b35f8...), the MSI (35172aa7...) and autorunners-v0.1.0-win-x64.zip (946116bb...,
  daemon+CLI+GUI). All three assets were downloaded back and SHA-256 verified identical to the local builds.
- Branch protection on main: required status check `fmt+clippy+test` (strict), enforce_admins=false so the
  repo owner can still push directly.
- Host redeployed to the v0.1.0 binaries via deploy.ps1 -NoBuild (daemon started 17:01:36Z); all 5 slots
  live/idle/health-pass with the same runner ids (385/386 win, 388/389/390 linux). jobs_done counters are
  in-memory and reset on supervisor restart; the jobs.jsonl history persists.

## 2026-12-07 12:21 ET - Post-release verification: MSI payload + sccache telemetry end-to-end
- CI on the docs commit e09e9cc also completed success (run 47873785347). Final sweep: no TODO/FIXME in the
  tree, no open issues/PRs, scheduled tasks Ready with last result 0, local HEAD == origin/main.
- MSI: this shell is non-elevated, so the package was verified by administrative extraction (msiexec /a,
  exit 0): the payload autorunners-gui.exe (12,208,128 B) extracted to PFiles\AutoRunners and launched
  successfully (window "AutoRunners", responding). A full registered per-machine install was not performed
  from the non-elevated shell; the NSIS installer already passed the full install/launch/uninstall cycle.
- sccache telemetry verified end-to-end on both pools. Servers confirmed listening (WSL 4231-4233 inside the
  slots; Windows 4251-4252, C:\ar\bin\sccache.exe). Finding: health_check on Idle/Busy slots only schedules
  the check before the next job, and the full-health probe compile stops its own short-lived server
  (slot.sh), so counters cannot accumulate that way. Instead, library-crate probe builds were run inside
  slot 1 of each pool with the exact slot job env (slot .env / ctx.env()): td-linux req=16 hits=1 miss=1
  cache=74.3 MB; td-win req=13 hits=1 miss=1 cache=78.5 MB — all reflected in daemon telemetry within one
  30 s probe cycle. Bin-crate and incremental compilations are reported not-cacheable by sccache, as expected.
- The td-linux pause/resume cycle used for the health check re-registered the linux slots: current GitHub
  ids 391/392/393 (linux-3/2/1); windows unchanged at 385/386. All online/idle/live.

## 2026-12-07 12:32 ET - Final three-way audit; per-machine MSI install needs elevation (blocked)
- Full audit with all three systems of record agreeing (no lag): supervisor status ids 393/392/391/386/385
  live/idle/health-pass with enforced limits; OS processes autorunnersd 41872 (v0.1.0, 12:01:36) + the five
  listeners from their slots (three WSL Runner.Listener under td-ci/1-3, two C:\ar\td-win\1-2); GitHub LIST
  ids 393/392/391/386/385 online/not busy with the correct labels. The old 12/3 Runner.Listener.exe
  (pid 6236, no path) is a pre-existing leftover and not managed by this fleet. Scheduled tasks Ready, last
  result 0. All three CI runs on e1c11a8 / e09e9cc / 2c02a5f completed success; local == origin/main at
  2c02a5f; release v0.1.0 not a draft/prerelease.
- Per-machine MSI install is genuinely blocked by privilege, not by the package: this session runs as
  SHIVATI\Luci with admin=False (verified via WindowsIdentity), and Register-ScheduledTask with
  RunLevel Highest is denied. The full installed/uninstall cycle therefore cannot be performed from here.
  What is verified instead: msiexec /a extraction (exit 0) yields PFiles\AutoRunners\autorunners-gui.exe
  (12,208,128 B) which launches and renders; the NSIS installer already passed the full install/launch/
  uninstall cycle; and the package hash is recorded in the release notes. If the user wants the per-machine
  cycle run, it needs one elevated msiexec /i + uninstall.exe /S performed interactively.
- Not-applicable checks: no TODO/FIXME in the tree, no open issues/PRs, nothing else outstanding.

## 2026-12-07 12:57 ET - MSI per-machine cycle verified (elevation via interactive UAC)
- With the user present to approve the UAC prompt, the full elevated MSI cycle ran from the v0.1.0 package
  (product {81582959-FAF1-4762-A071-E9CAA43AFA6F}): msiexec /i exit 0, the installed
  autorunners-gui.exe launched (window "AutoRunners", responding), msiexec /x exit 0, and both the exe and
  the registry entry were gone afterwards.
- Install location is %LOCALAPPDATA%\AutoRunners\ — the same folder as daemon runtime state — for both the
  MSI and NSIS installers (Tauri per-user default). Uninstall was verified non-destructive both times:
  api-token and daemon.json intact, daemon ping OK, runners unaffected (393/392/391/386/385 online/idle).
  The deploy.ps1 copy under %LOCALAPPDATA%\Programs\AutoRunners remains the primary install path.
- This closes the last open verification item; nothing else outstanding.

## 2026-12-07 13:53 ET - Incident: rustup primer deleted during first big TD core run; repaired
- 18:19Z TD core run 47889330567 landed real jobs on td-linux-1/2/3 + td-win-1 (fuzz-smoke Failed on
  linux-1; the other three Succeeded). Immediately after those jobs, post-job health checks failed on all
  four slots and quarantined them: WSL slots reported "rustup not runnable; rustc/cargo not found",
  td-win-1 "cannot start rustc/cargo (os error 2)". td-win-2 looked healthy only because Idle slots defer
  health checks; it shared the same broken rustup home.
- Root cause: the rustup primer binary was deleted from both shared rustup homes at job time —
  /home/gh-runner/.cargo/bin/rustup (td-ci) and C:\ar\rust\cargo\bin\rustup.exe — leaving dangling shims
  while toolchains and settings stayed intact (direct toolchain rustc worked throughout). The deleter is
  not determined: timing fits the jobs' toolchain-setup steps and/or the co-resident sbx sandbox runner
  registered on this repo (sbx-linux-1796667656-4648, labels self-hosted/Linux/X64/sandbox/wsl-server).
  No AutoRunners op ran between job start and the failures.
- Repair (done): restored rustup-init 1.29.3 primers in both homes, verified rustup/cargo/rustc under
  slot PATHs, forced synchronous full health checks (23/23 per linux slot, 12/12 on td-win-1), and the
  slots re-registered live/idle/health-pass (linux 397/398/399, td-win-1 400, td-win-2 unchanged 385),
  agreeing on supervisor status and the GitHub LIST. Real-job sccache counters are now visible
  (td-linux req=177 hits=4 cache=148.5 MB from the core jobs).
- Recommended hardening (not yet done): make prepare() self-heal a missing primer (probe
  `rustup --version`, re-download the primer if absent) so a recurrence quarantines nothing; and decide
  whether TD workflows should target [self-hosted, autorunners, ...] labels instead of generic
  [self-hosted, Linux, X64], which currently also matches the sbx sandbox fleet.

## 2026-12-07 14:55 ET - 0.1.2: primer heal fixed (probe by path), verified live; v0.1.2 released
- Recurrence confirmed: the primer deletion happens after TD jobs that use the toolchain setup actions
  (post-run cleanup). During the 19:00:30Z TD CI run, linux-2's fuzz job (succeeded 19:00:26Z) and
  linux-3's fmt job (succeeded 19:01:26Z) each lost /home/gh-runner/.cargo/bin/rustup immediately at job
  end; linux-1's check job finished Failed at 19:03:29Z; td-win-2's Windows build job (finished
  19:21:49Z) likewise deleted C:\ar\rust\cargo\bin\rustup.exe. The 0.1.1 daemon healed all three Linux
  slots on redeploy (with transient cross-slot "Text file busy" races that the daemon's retry absorbed)
  but td-win stayed quarantined: its heal probed `rustup` by name and passed via a stray host rustup on
  PATH, while the cargo-bin symlinks to the missing primer dangled.
- Fix in 15c05c5 (0.1.2): the Windows heal probes the primer by absolute path and installs via a per-pid
  temp file + rename; the WSL heal script uses a per-process temp suffix. 0.1.1 was never tagged or
  released; 0.1.2 supersedes it. Gates green locally (fmt, clippy -D warnings, 28 tests).
- Live verification on the redeployed 0.1.2 daemon (pid 207204, started 19:45:59Z): the Windows primer,
  missing at deploy time, was restored during slot registration and both win slots went live/idle/
  health-pass (ids 410/411). Artificial WSL test: pause td-linux -> delete ~/.cargo/bin/rustup ->
  resume -> primer restored, slots idle/pass (ids 412/413/414). GitHub LIST agrees throughout
  (plus the unrelated busy sbx sandbox runners).
- CI run for 15c05c5 (47902834286) initially never appeared: GitHub was under a partial outage,
  delaying run creation by ~11 minutes; it then completed success. The tag was created only after that.
- Release v0.1.2: https://github.com/LoopyLuci/AutoRunners/releases/tag/v0.1.2 with NSIS setup
  (sha256 74342dbb...), MSI (cd8c5a2e...) and autorunners-v0.1.2-win-x64.zip (83fec936...), all
  downloaded back and SHA-256 verified identical to the local builds.
- Remaining by design: TD workflows still use generic [self-hosted, Linux, X64] labels (also matching
  the co-resident sbx sandbox fleet); the installer install-dir wart and the ephemeral sccache/job
  counters noted earlier are unchanged.


## 2026-12-07 15:56 ET - 0.1.3: counters persist across restarts; Lost-job diagnosis; v0.1.3 released
- td-linux-2 "Lost" jobs diagnosed from the daemon log: its Runner.Listener was terminated externally
  mid-job twice (exit 15 / SIGTERM at 20:05:37Z and 20:18:18Z, build-linux attempts), with additional
  idle exits (exit 0) and quick health passes between — not OOM (SIGTERM, not SIGKILL; health passed
  immediately after each exit) and not a code fault. The pattern correlates with sbx sandbox runner
  churn in the same td-ci distro. The daemon already mitigates (listener restart, re-register,
  infra re-run within the attempt cap); structural isolation (a dedicated distro for these slots) is
  deferred as disproportionate while mitigation holds, and worth revisiting only if Lost recurs often.
- Primer deleter: TD's workflows contain no rustup/cargo cleanup steps (grep over ci/core-ci/core/
  core-sync/harbor is empty) and actions-rust-lang/setup-rust-toolchain has no post-step uninstall —
  co-tenant teardown in the shared environments remains the prime suspect. The prepare() heal makes
  the identity moot for fleet health.
- Decisions recorded: (1) TD label policy — keep the generic [self-hosted, Linux, X64] labels; the sbx
  fleet is useful overflow parallelism and the heal/rerun path absorbs interference. (2) Installer
  install-dir wart — wontfix: both installers are proven non-destructive and Tauri offers no clean
  custom-install-dir knob without custom templates (risk > benefit); the deploy.ps1 Programs path
  remains primary.
- Counter persistence in 93230cb (0.1.3): slot jobs_done is seeded from the deduped jobs.jsonl finished
  counts at creation; the sccache probe loop persists last-known per-pool stats to sccache-state.json
  (tmp+rename each probe), seeded at startup so a supervisor restart doesn't zero the display before
  the first live probe. Live sccache counters still reset when slot servers restart — persistence
  bridges supervisor restarts only. Verified on redeploy: status counts exactly matched the ledger
  (td-linux 10/12/7, td-win 4/4) and sccache-state.json was written by the new probe loop.
- Release v0.1.3: tag pushed at 93230cb only after CI green (run 47914596713; local gates on the
  identical tree: fmt/clippy -D warnings clean, 30 tests). Release
  https://github.com/LoopyLuci/AutoRunners/releases/tag/v0.1.3 carries NSIS setup (sha256 f229a72c...),
  MSI (cab7d26f...) and autorunners-v0.1.3-win-x64.zip (b18c61b9...), all downloaded back and
  SHA-256 verified identical to the local builds. 0.1.1 remains untagged/superseded.

## 2026-12-07 17:17 ET - 0.1.4: native egui GUI replaces the Tauri shell; v0.1.4 released
- apps/desktop/autorunners-gui is now a fully native Rust egui application (native window, no webview);
  the Tauri app and web frontend are removed, and deploy.ps1 installs autorunners-gui.exe from
  target/release unchanged. Sidebar navigation: Dashboard, Pools, Jobs, Events, Operations, Interfaces,
  Settings, Config (F2/F3/F4/F6/F7/F8/F9, F5/Ctrl+R refresh). Dashboard has a diagnostic strip (token
  file, daemon reachability, supervisor state, slot health, config problems), KPI cards with a
  thread-budget bar, a CPU-history sparkline, the slots table, and per-pool sccache cards. Pools page
  controls start/pause/resume/health and confirm-gated live/probe switching; Jobs has a filter and the
  infra-rerun form; Operations covers recovery scan, power simulation, stop-now, token rotation and
  autostart install — destructive actions are confirm-gated in the UI and the daemon still enforces
  confirm=true server-side. Settings persist refresh interval, auto-refresh, theme, confirmation
  toggle, endpoint override, last page/filters and window size (gui-settings.json). Fetches run on
  worker threads via ar-core Client (endpoint/token re-read per call); results surface as toasts.
- Dashboard layout polish after the first screenshot showed the KPI row overflowing the window edge:
  KPIs now use a 3-column grid and the sparkline gets its own full-width row. Verified live by
  screenshot against the 0.1.4 daemon: dashboard fitted with seeded counters (10/12/7/4/4), and F3
  navigation to Jobs rendering the full history including the Lost attempts.
- Installers are now hand-authored in scripts/installer/ (autorunners.nsi, autorunners.wxs) since the
  Tauri bundler is gone; both install all three exes to %LOCALAPPDATA%\Programs\AutoRunners (the
  deploy.ps1 layout) with shortcuts and an uninstaller. NSIS verified by silent install to a scratch
  dir (three exes present, GUI launches, clean uninstall). MSI: WiX v3 schema fixes (Cabinet
  attribute, legal File Ids, HKCU KeyPath + RemoveFile/RemoveFolder cleanup), built with light -sval
  for the remaining per-user ICE quirks, verified by msiexec /a extraction + launch. Upgrade note:
  prior Tauri installers placed only the GUI in %LOCALAPPDATA%\AutoRunners; that copy can be deleted
  manually.
- Tag v0.1.4 was first placed at 7bdf3b1 (GUI + layout), then force-moved to 6588829 to include the
  installer definitions before any release existed (peeled tag == 6588829). CI green on all three
  commits (47925113332, 47928051439, 47931076266; local gates fmt/clippy -D warnings clean, 30 tests).
- Release v0.1.4: https://github.com/LoopyLuci/AutoRunners/releases/tag/v0.1.4 carries NSIS setup
  (sha256 567a00eb...), MSI (c08ccb1f...) and autorunners-v0.1.4-win-x64.zip (52434744...), all
  downloaded back and SHA-256 verified identical to the local builds.

## 2026-12-07 19:34 ET - 0.1.5: sccache job-end snapshots; heal holds through TD rerun
- Job-finished events now carry the pool's last-probed sccache stats snapshot (telemetry::
  sccache_snapshot_value, unit-tested) in the event `data`, so per-job cache history lands in
  events.jsonl even though live counters reset whenever a slot server restarts. The snapshot is
  best-effort (last probe, up to 30 s old) and only on the normal job-end path — Lost jobs whose
  listener dies mid-job don't emit one. First live snapshots are expected at the next job finishes
  under 0.1.5.
- Heal-in-production evidence: during the forced rerun of TD CI run 47897285690's failed jobs
  (check/audit/build-linux), primers deleted by job post-run steps were restored by the prepare()
  heal and no slot was left quarantined at completion checks; the fleet ended all live/idle/
  health-pass agreeing with GitHub. td-linux-2's build job was Lost once more (00:22:08Z, external
  SIGTERM pattern) and exhausted its rerun cap, so the run completed failure — recorded honestly,
  not a fleet fault. Counter persistence from 0.1.3 verified again on the 0.1.5 redeploy:
  jobs_done seeded exactly from the ledger (td-linux 11/13/8, td-win 4/4) and sccache-state.json
  written by the new probe loop.
- Installer definitions bumped to 0.1.5 (scripts/installer). NSIS silent install to a scratch dir,
  GUI launch, and uninstall verified on the 0.1.5 asset; MSI verified by msiexec /a extraction +
  launch (built with light -sval for the remaining per-user ICE quirks; HKCU keypath and
  RemoveFile/RemoveFolder cleanup are in the .wxs).
- Release v0.1.5: tag pushed at 08ce6c3 only after CI green (run 47953166518; local gates on the
  identical tree: fmt/clippy -D warnings clean, 32 tests). Release
  https://github.com/LoopyLuci/AutoRunners/releases/tag/v0.1.5 carries NSIS setup (sha256 fd102e41...),
  MSI (c14b3209...) and autorunners-v0.1.5-win-x64.zip (db05dd73...), all downloaded back and
  SHA-256 verified identical to the local builds.

## 2026-12-08: SmartMoneyNinja moved onto AutoRunners; DevPlat and ComputeFabric integration (0.1.6 work)

- SmartMoneyNinja's two standalone runners (`smn-wsl` in its own `smn-runner` WSL distro, `SHIVATI-smn` Windows
  service) were replaced by pools `smn-linux` and `smn-win`. The old runners were removed from GitHub, the service
  disabled, the keep-alive tasks removed and the `smn-runner` distro deleted. TransferDaemon pools went to 2+1 slots so
  the fleet stays at 20 threads / 24064 MB. `td-ci` gained `gh`, openssh-client, Xvfb and the Qt runtime libraries.
- Verified on the new slots: SMN `uptime` and the full `security` workflow (pip-audit, pnpm audit, gitleaks, CodeQL
  python + javascript-typescript). CodeQL was OOM-killed at the 2560 MB scope until `CODEQL_RAM=2048` was set in the
  pool env; the kills were classified infra, re-run, and the slot quarantined after two (the new quarantine path).
- Live bug found and fixed (8d3d8d9): a slot re-registering under a name GitHub still held busy looped on "session
  already exists". Slots now delete their old registrations first and use a fresh `.rN` name when one cannot be
  deleted yet; seen working live (`.r2` after a killed CodeQL job).
- Forge trait with GitHub and DevPlat backends; DevPlat slots run `devplat runner --claim --once` (full claim/finish
  cycle tested against a real DevPlat server). Optional ComputeFabric registration (`[fabric]`, off by default).

## 2026-12-09: multi-host (0.1.6 work)

- New `[[remote]]` hosts, `host=` on every operation, `fleet` / `remote_add` / `remote_remove` / `pool_move`, a GUI Fleet page
  and `remotes` in `status` (docs/MULTI-HOST.md). Each host keeps its own daemon, config, budget and autostart; the local
  daemon keeps an ssh tunnel to each remote's loopback API, polls it every 5 s (8 s timeout) and forwards operations.
  Unreachable remotes are reported, never waited for. Tests cover config validation, forwarding, implicit pool routing,
  `host=all` merging, an unreachable remote next to a healthy local fleet, and `pool_move` (order, rollback, busy pool, target
  rejection). Config-shape unit tests now read a frozen `crates/ar-core/fixtures/reference.toml` instead of the live config
  (three of them were already failing against the Transferd pools).
- vega-box (Ryzen 5 1600, 6c/12t, 32 GB; shared with other server work) installed: binaries in
  `%LOCALAPPDATA%\Programs\AutoRunners`, config `H:\ar\autorunners.toml` (budget 8 threads / 16 GB), runner root `H:\ar\tdx-win`,
  scheduled tasks installed with `autostart --install`. WSL distro `Ubuntu-24.04-CI` bootstrapped with
  `scripts/wsl-ci-bootstrap.sh` (gh-runner user, no drive mounts) and provisioned (rust stable+nightly, sccache, cargo-audit,
  cargo-fuzz, runner 2.338.2). Visual Studio 2022 Build Tools with the C++ workload were already present, so `tdx-win` is an
  msvc pool. All three slots pass their health check; registration waits for a valid `gh` login on vega-box.


## 2026-12-22: a rustup home per slot (deployed the same day, see below)

- Failure: on the same `td-ci` user, Transferd's `fuzz smoke` (`dtolnay/rust-toolchain@nightly`, started 19:27:14Z) and
  ModelMistress's `rust` job (`@stable`, 19:27:19Z) shared `~/.rustup`. The default flipped between them and
  `cargo clippy` failed with "'cargo-clippy' is not installed for the toolchain 'nightly-x86_64-unknown-linux-gnu'".
  Windows slots had the same fault through the shared `C:\ar\rust\rustup`.
- Fix: every slot gets its own `RUSTUP_HOME`, with `toolchains` and `update-hashes` linked to the shared one (README,
  "Rust toolchains in slots"). `prepare` creates and resets it: `slot.sh rustup-home` (run as the slot user) in WSL,
  `backend::seed_rustup_home` on Windows. `provision` still installs into the shared home.
- Checked: unit tests for both implementations (the WSL one runs `slot.sh` in bash). Against real rustup, using
  throwaway homes: in `td-ci`, `rustup default nightly` in one home reproduced the clippy error there while the other
  stayed on stable and compiled; on Windows the junctioned toolchain ran and compiled, and unsetting one home's
  default left the other alone. The shared settings did not change.
- Not checked: a `rustup toolchain install` that writes through the links, and a real CI job. Both need the daemon
  redeployed (`scripts\deploy.ps1`, which restarts the service: pause the pools first).

## 2026-12-22: root does no file work where jobs can write (deployed the same day, see below)

- Flaw, found by reading the code: in WSL slots, root acted on paths the shared job user can write. The rustup primer
  self-heal ran `~/.cargo/bin/rustup` as root. `slot.sh health` sourced the slot's `.env` as root and wrote and
  re-owned probe files in `_work`. `prepare` wrote and re-owned `.env` and `.path` through whatever was there.
  `provision.sh` copied a file from the user's home to another path in it, ran `chown -R` on `~/ar`, and built a
  sudoers file at the fixed name `/tmp/ar-sudo`.
- Fix: README, "What runs as root in a WSL distro".
- Checked: `cargo test` (119 passed, 2 ignored: they need a DevPlat binary), clippy with warnings denied, fmt. Six of
  the seven new tests failed before the fix; the seventh checks that `config` still works. They run the scripts in Git
  Bash with stand-ins for `id` and `runuser`; `provision.sh` is only checked as text.
- Not checked: any run inside a distro. That needs a redeploy (`scripts\deploy.ps1`, pools paused first).
- One-time step on shivati before adding slots to these pools (root-owned as of today, seen read-only in `td-ci`):
  `wsl -d td-ci -u root --exec chown -h gh-runner:gh-runner /home/gh-runner/ar/td-linux /home/gh-runner/ar/tdx-linux /home/gh-runner/ar/smn-linux /home/gh-runner/ar/mm-linux`.
  vega-box was not looked at.
- Still open: `scripts/bench-linux.sh` (run by hand, as root) has the same fault. A copy is in `td-ci` under
  `/opt/autorunners`.

## 2026-12-22 22:36 ET: both fixes deployed on shivati

- Release build, the three pools paused while idle, then `scripts\deploy.ps1 -NoBuild`.
- Checked: the installed executables equal the build; `slot.sh` and `provision.sh` in `td-ci` equal the source
  with CR removed; all three slots passed their health checks and registered; the one-time `chown` above ran, and
  nothing under `/home/gh-runner/ar` is root-owned (checked to depth 3).
- Not checked: a real CI job or `provision` with the new scripts, and a `rustup toolchain install` that writes
  through the links.
- Found: a single-pool pause did not survive the restart. The daemon logged "pool X stays paused", and the slots
  then registered and listened anyway. Cause and fix: next section.
- vega-box still runs the old build.

## 2026-12-22: a pause was dropped unless the slot was waiting or listening (deployed 22:46 ET)

- Cause: `set_desired` and `reconcile` used `watch::Sender::send`, which fails and keeps the old value when nothing
  is subscribed. A slot subscribes only while it waits or listens, so a `pause`, `stop` or slot removal sent while
  it was preparing, health-checking or registering was discarded, although the command reported success. At startup
  the saved pause went out that way, so it did not hold.
- Fix: `send_replace`; the listener loop acts on the value it starts with (`Slot::follow_desired`); `reconcile`
  starts the slots of a paused pool paused. That also covers slots a config change adds to a paused pool, which
  started running whenever another pool was running.
- Checked: `daemon::pause_tests`. Its two behaviour tests failed before the fix; the third covers the new helper.
  `cargo test` (122 passed, 2 ignored), clippy with warnings denied, fmt.
- Deployed on shivati (`scripts\deploy.ps1 -NoBuild`, the three pools paused first). Checked live: all three stayed
  paused across the restart, with no health check, registration or listener. Then `smn-win` was resumed and paused
  again while "registering with GitHub": it ended paused, with no listener process and its registration removed.
- Not checked live: `stop`, slot removal, and adding slots to a paused pool. vega-box still runs the old build.

## 2026-12-22 23:38 ET: both commits deployed on vega-box

- Copied `autorunnersd.exe` and `autorunners.exe` built on shivati (no CPU-specific flags) into
  `%LOCALAPPDATA%\Programs\AutoRunners`, swapped them in and restarted the `AutoRunners Service` task. The old
  ones are kept beside them as `*.prev.exe`. vega-box was paused before and was left paused.
- Checked: the copies' hashes; the daemon came back "starting paused" with no listeners; the scripts in
  `Ubuntu-24.04-CI` equal the source; the full health check passed on all three paused slots; nothing under
  `/home/gh-runner/ar` is root-owned (checked to depth 4).
- Noted, older than this update: `cargo-audit` and `cargo-fuzz` are missing from the shared cargo `bin` there
  (health warns; last found 2026-12-13). `provision` would reinstall them.
- Not checked: a real job on the new build.

## 2026-12-23 00:39 ET: vega-box resumed; Windows checkout fix and a shared cargo home

- All three pools on vega-box were resumed and took jobs.
- Transferd's `build relay binaries (Windows)` failed in `actions/checkout` with `Host key verification failed`, as it
  had the day before the update: the account's global git config rewrites `https://github.com/` to SSH. `tdx-win` now
  has its own, `GIT_CONFIG_GLOBAL = 'H:\ar\tdx-win.gitconfig'` in `[pool.env]` (the config as it was is beside it,
  `autorunners.toml.bak-20261223`). The account's git config is unchanged. `actions/checkout` runs
  `git config --global`, so expect it to add a `safe.directory` line to that file on each job.
- Checked: the config validated; `git ls-remote --get-url` gives HTTPS with the new file and SSH without it; the slot
  restarted and is listening. Not checked yet: the job itself. A re-run is queued to start when the run finishes.
- Found, not fixed: Linux slots share `~/.cargo`, and `Swatinem/rust-cache`'s post step cleans it. In a TransferDaemon
  job the registry clean started at 05:38:10Z; Transferd's `dependency audit`, compiling `aws-lc-sys` on the other
  slot, failed at 05:38:12Z with "No such file or directory". With `cache-bin: true` the same step also removes files
  that were in `~/.cargo/bin` before the job, which would explain the missing `cargo-audit` and `cargo-fuzz` (and may
  explain the rustup primer deleted on 2026-12-07). Older than today's update.
- Possible fixes: a cargo home per slot, as for rustup; or `cache-bin: "false"` and `cache-all-crates: "true"` in every
  workflow that uses that action.

## 2026-12-23: a cargo home per Linux slot (deployed the same day, see below)

- Fix for the above: README, "Cargo homes in Linux slots". `slot.sh cargo-home` (run as the slot user; `prepare` does
  it), `CARGO_HOME` and `PATH` from `SlotCtx::env`. The primer self-heal now runs before `prepare`, which copies the
  shared `bin`.
- Checked: `cargo test` (127 passed, 2 ignored: they need a DevPlat binary), clippy with warnings denied, fmt. Four of
  the five new tests failed before the fix; the fifth checks that a pool's own `CARGO_HOME` is kept.
- Not checked: anything against real cargo or rustup. The full health check after a deploy is the first such run
  (rustup's proxies and a `cargo run` probe through the slot's home).
- Expect one cold build per Linux slot after the deploy: an empty registry, and source paths that sccache and the cache
  action have not seen.
- After deploying, run `provision` on each host to put `cargo-audit` and `cargo-fuzz` back in the shared `bin`
  (both gone on shivati, `cargo-audit` on vega-box).
- Windows slots still share one cargo home (shivati has two: `td-win`, `smn-win`), so the same can happen there.

## 2026-12-23 00:53 ET: cargo home per slot deployed on shivati

- Release build, the three idle pools paused, `scripts\deploy.ps1 -NoBuild`. The first run was cancelled by the terminal
  tool after it had stopped the daemon and before the copy; running it again was enough.
- Checked: the installed executables equal the build; `slot.sh` and `provision.sh` in `td-ci` equal the source with CR
  removed; the daemon came back paused; the full health check passed on all three slots while paused, including the
  `cargo run` probe on `smn-linux` through its own cargo home. In that home: rustup's proxies are links to a copied
  `rustup`, `cargo` and `rustup` resolve to it, and the toolchain comes from the slot's rustup home. The shared `bin`
  was not changed. All three pools resumed, registered and are listening.
- Not checked: a real job, `rustup toolchain install` or `cargo install` in a slot's home.
- Not done: `provision` (`cargo-audit` and `cargo-fuzz` are still missing), vega-box.

## 2026-12-23 01:01 ET: cargo home per slot deployed on vega-box; Windows runner had no `rustc`

- vega-box was paused with drain while one job ran, then the same build was copied in and `AutoRunners Service`
  restarted. The previous executables are beside them as `*.af67d0a.exe` (the older `*.prev.exe` are still there).
- Checked: hashes of the copies; the daemon came back paused; the scripts in `Ubuntu-24.04-CI` equal the source; the
  full health check passed on all three slots while paused; resumed, all three listening.
- `tdx-win`'s checkout now passes (its own git config, above). The job then failed in `dtolnay/rust-toolchain` with
  `rustc: command not found`: `H:\ar\rust\cargo\bin` held only `rustup.exe`. Added the 13 proxies as relative symlinks
  to it, as on shivati (from an elevated ssh session). With the slot's `PATH` alone, `rustc` and `cargo` now run.
- Found, not fixed: the Windows health check passed while a job could not find `rustc`. `run_cmd` looks programs up on
  the daemon's `PATH` when the slot's does not have them, so the account's own Rust answered. It should resolve them
  with `which_like_runner` on the slot's `PATH`.
- Windows slots still share a cargo home. `rustup.exe` there is a plain file, so `rust-cache` can delete it after a
  successful job; `prepare` restores it, but not the proxies.
- Re-ran Transferd's two failed jobs: `build relay binaries (Windows)` and `dependency audit` both succeeded. Every
  earlier job of `tdx-win` in the event log had failed. After the job `rustup.exe` had been rewritten and the 13 links
  were still there.
- On shivati, `smn-linux` also ran a real job (`mirror`) successfully on the new build.

## 2026-12-23: Windows health check looks on the slot's PATH; a cargo home per Windows slot (not deployed)

- Health check: `win_health` now finds `pwsh`, `rustup`, `rustc` and `cargo` with `which_like_runner` on the slot's
  `PATH` and fails when they are not there (`run_slot_cmd`). Both tests for it failed before the fix: the account's
  own `rustup` answered.
- Cargo homes: README, "Cargo homes in slots". `prepare` builds `<base>\rust\cargo-slots\<runner name>` from the shared
  home, with rustup's proxies as hard links to the slot's own `rustup.exe` (no privilege needed). `provision` still
  installs into the shared homes.
- Checked: `cargo test`, clippy with warnings denied, fmt. Once, with real rustup 1.29.3 in a scratch folder (not
  `C:\ar`): after `prepare`, the full health check's Rust checks passed through the slot's `bin`, including the probe
  build, and passed again after every file in `bin` was deleted and `prepare` ran again.
- **Before deploying to shivati:** `smn-win` sets its own `PATH` in `config/autorunners.toml`, with no cargo `bin` on
  it, and its health check passed only through the daemon's `PATH`. With this build it fails on `rustup`,
  `rust:stable-msvc` and `cargo-build`, and the slot will not register. Either add
  `C:\ar\rust\cargo-slots\ar-shivati-smn-win-1\bin` to that `PATH`, or decide that the pool needs no Rust and change
  the check.
- Not checked: a real job, `dtolnay/rust-toolchain` or `Swatinem/rust-cache` against a slot's home, or a deploy on
  either host.
- Expect one cold build per Windows slot after the deploy: an empty registry. The registry in `<base>\rust\cargo` is
  no longer used by slots and stays on disk.
