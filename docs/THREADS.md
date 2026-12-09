# Thread budget and layout

> **Dynamic allocation (default):** `threads_per_runner` is each slot's **guaranteed minimum**. A slot that is
> running a job borrows the threads idle slots are not using. See "Dynamic allocation" below.
>
> **Default since 2026-12-08:** `max_threads = 16`, every pool at `threads_per_runner = 3` (5 runners = 15 threads), leaving more of the host free. The measurements below were taken at the old 20-thread split.

## Dynamic allocation

`[allocation] mode = "dynamic"` (the default; `"static"` keeps every slot on its own fixed CPUs, as before).

- **Minimum.** Every slot has a *home*: `threads_per_runner` CPUs from the fixed plan below. A busy slot always holds
  its whole home, so a job never gets fewer threads than the pool promises. `Config::validate` still requires the sum
  of minimums over all slots to fit `budget.max_threads` (and the Windows/WSL CPU ranges).
- **Lending.** The home CPUs of every slot that is not running a job (idle, paused, starting) are lent to busy slots
  **on the same platform**. Windows host CPUs and WSL VM vCPUs are separate pools; a CPU never crosses over.
  Pools: Windows = host CPU `windows_cpu_base` up to the last host CPU; WSL = vCPUs `0..wsl_vm_processors`.
- **Spare budget.** `max_threads - sum of minimums` more threads can be used on CPUs that are in nobody's home
  (inside the platform's pool). Lent CPUs cost nothing, so the distinct CPUs AutoRunners can touch never pass
  `max_threads` (telemetry `threads_allocated` counts distinct CPUs).
- **Sharing.** Extra threads are handed out one at a time to the busy slot with the smallest `extra / weight`, where
  weight = `priority - lowest busy priority + 1`. Equal priorities split evenly; shipped `td-*` = 2 and `smn-*` = 1
  give td about two thirds of what is lent. A pool's `max_threads_per_runner` (optional) caps one slot; the rest
  flows on to the others.
- **Reclaim.** When an idle slot starts a job its home is excluded from every borrower on the next rebalance
  (at once, not on the next tick), and the borrowers drop exactly those CPUs. CPUs a slot already holds are kept
  when it still qualifies, so a rebalance moves as few CPUs as possible.
- **When.** The daemon rebalances on every job start and finish (150 ms debounce) and every
  `allocation.tick_secs` (5 s). The allocator itself is a pure function (`ar_core::alloc::allocate`, unit-tested).

How it is applied live (a failure is logged as an `alloc` event, the slot keeps its old set, no job is ever
killed; the retry comes after 30 s):

| Platform | Mechanism |
| --- | --- |
| Windows | `SetInformationJobObject` on the slot's running job object: the affinity limit changes and Windows re-pins the running processes. Memory limit and flags stay as they are. |
| WSL | The slot's systemd scope is started with `AllowedCPUs=` (cgroup v2 `cpuset.cpus`, no `taskset`); `slot.sh cpus` rewrites it with `systemctl set-property --runtime`, falling back to writing `cpuset.cpus` directly. If the VM has no cpuset controller or systemd < 244, the scope falls back to a fixed `taskset` and that slot keeps its minimum (logged). `cpu.max` is not used (CPU weight stays at 60). |

Job environment: `CARGO_BUILD_JOBS`, `RUST_TEST_THREADS`, `CMAKE_BUILD_PARALLEL_LEVEL`, `NUMBER_OF_PROCESSORS`,
`MAKEFLAGS` and `AUTORUNNERS_CPUS` are fixed when the runner listener starts, which is before the job arrives. In
dynamic mode they are sized for what a job starting on that slot would get at that moment (its minimum plus what
is lendable), not the minimum. The CPU set then follows the load; a job that started big and later loses
borrowed CPUs is just oversubscribed for a while. Memory limits do not grow with threads: on pools whose
`memory_mb_per_runner` is tight (the WSL pools) set `max_threads_per_runner` (shipped: 6 for both).

Settings: `allocation` / `allocation_set` operations (`GET`/`PATCH /api/v1/allocation`), the Settings page toggle
"Thread allocation", pool `priority` and `max_threads_per_runner` through `pool_set` and the Pools page. Switching
mode restarts idle slots (a running job finishes first); changing a priority or a maximum restarts nothing.
Telemetry and `status` report per slot `threads` (now) and `threads_min` (reserved); the Slots table shows "now / min".
Old configs without `[allocation]`, `priority` or `max_threads_per_runner` load unchanged: dynamic, priority 0, no maximum.

## Fixed plan (the minimums)

How the old 20-thread budget was spent, and why (this is also the *home* of each slot in dynamic mode). The numbers in `config/autorunners.toml`
are validated on every load (`Config::validate`); the unit tests
`shipped_config_is_valid_and_within_12_to_16_threads` and `plan_has_disjoint_cpus_per_platform`
pin them; `dynamic_allocation_on_the_shipped_config_keeps_minimums_and_budget` runs the allocator over every
combination of busy slots.

## Host and budget

- Host "shivati": 24 logical CPUs, 64 GB RAM (telemetry reports `host_threads` and
  `host_mem_total_mb` live on `GET /api/v1/telemetry`).
- Hard caps in `[budget]`: `max_threads = 20`, `max_memory_mb = 24576`. These are sums
  over every enabled pool in every enabled repo — the supervisor refuses a config that
  exceeds either cap, and `pool_set`/`config_set` are budget-checked the same way.
- The cap is deliberately below the host size: the machine is also a desktop, and the
  WSL2 VM is shared with a runner AutoRunners does not manage (`smn-runner`).

## Where the threads go

| Pool | Slots | CPUs per slot | Threads | Memory limit per slot | Sum |
| --- | --- | --- | --- | --- | --- |
| `td-linux` (WSL, distro `td-ci`) | 3 | VM vCPU 0-3, 4-7, 8-11 | 4 | 2560 MB (cgroup `memory.max`) | 12 threads / 7680 MB |
| `td-win` (Windows) | 2 | host logical 12-15, 16-19 | 4 | 8192 MB (job-object limit) | 8 threads / 16384 MB |
| Total | 5 | | | | 20 threads / 24064 MB |

Windows slots are pinned with a job-object affinity mask starting at
`budget.windows_cpu_base = 12`, so they occupy host logical CPUs 12..19 and leave
0..11 to the desktop and to WSL scheduling. Linux slots run inside the shared
`td-ci` WSL2 VM (`%USERPROFILE%\.wslconfig`: 12 processors, 8 GB); inside the VM each
slot is pinned with `taskset` to a disjoint vCPU range and capped with a systemd
cgroup scope (`memory.max`). AutoRunners never edits `.wslconfig` — changing it
restarts every distro on the VM, including ones it does not own.

Enforcement is visible per slot in `status` (`enforced` field) and in telemetry:
Windows slots report job-object affinity/limits, WSL slots report the cgroup scope,
memory max, taskset affinity and process count. `CARGO_BUILD_JOBS`,
`RUST_TEST_THREADS` and `MAKEFLAGS` are set per slot to the slot's thread count, and
the smoke workflow asserts the affinity a job process actually sees
(`docs/PROGRESS.md`, Step 2).

## Why 3 + 2 slots of 4 threads

Measured on `td-ci`, pinned, cold cache (see `docs/PROGRESS.md`, "Benchmarks"):

- Relay build, per-build wall time vs concurrent slots N:
  N=2 61.8 s, N=3 44.9 s, N=4 36.4 s, N=6 30.4 s, N=8 26.7 s, N=12 25.1 s —
  throughput keeps rising, but per-build latency flattens hard after N=4.
- Full `cargo test --workspace --all-features --no-run`: N=4 took 882 s with a
  2138 MB anonymous-memory peak (the N=3 number, 1272 s, was contaminated by a
  concurrent Windows build). The peak sits close to the 2560 MB per-slot cap, which
  is what fixes the cap: enough headroom for the heaviest observed build, small
  enough that three Linux slots plus the Windows job limits stay inside the
  24576 MB sum-of-limits budget.
- 3 Linux slots x 4 threads exactly fill the 12-vCPU VM; a 4th slot would oversubscribe
  it. On the Windows side, 2 slots x 4 threads on CPUs 12..19 keep the desktop CPUs
  (0..11) clear while still doubling build throughput.

sccache is per-slot (server inside the slot scope, 20 GB cache each): the Linux pool
owns ports 4231-4233, the Windows pool 4251-4252 (`sccache_port` + slot number).
`Config::validate` rejects overlapping port ranges, and the pools were moved apart
(Windows to 4250) when that check first fired. Warm-cache hit rates measured in smoke
runs: Linux 97-100 %, Windows 99.22 %.

## Repos without pools

`LoopyLuci/WearableAI` is listed in `[[repo]]` but has no pool: its workflows use
GitHub-hosted runners (`ubuntu-latest`/`windows-latest`), so a self-hosted runner
would never receive a job. Add a pool only when a workflow asks for
`[self-hosted, ...]` labels the pool provides (see `labels_for` in
`crates/ar-core/src/config.rs` for probe vs live label sets).

## Changing the layout

Edit pools in `config/autorunners.toml` (validated on load) or use the `pool_set` /
`pool_add` operations. Anything over budget, any overlapping sccache port range, or
any shared slot root is rejected before it is applied; slots are health-checked
before they (re)register after a layout change.
