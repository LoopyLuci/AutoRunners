# Multi-host: one fleet over several machines

A runner has to run where the work happens (the CPUs, the toolchains, the disks), so AutoRunners does not
stretch one daemon over a network. **Every host runs its own `autorunnersd`** with its own config, budget,
autostart tasks and runner roots. What this feature adds is a way for the daemons to see and steer each other,
so one machine can offload CI to another and you still operate a single fleet.

```
  this PC (shivati)                               vega-box
  autorunnersd  127.0.0.1:47800                   autorunnersd  127.0.0.1:47800   (loopback only)
     |  [[remote]] vega-box                           ^
     |  ssh -N -L 127.0.0.1:47801:127.0.0.1:47800 --->|   one ssh connection, no firewall rule
     +-- polls status/config every 5 s, forwards ops, merges status/jobs/events
```

No port is opened on any machine: the remote daemon keeps binding only loopback, and the local daemon keeps an
`ssh -N -L` tunnel to it (key-based, `BatchMode=yes`, so it never prompts). Without `ssh` set the `url` can be any
address you already reach (a VPN address, for instance).

## Configuration

On the host that watches (this PC):

```toml
[[remote]]
name = "vega-box"                                  # the remote's host.name
url = "http://127.0.0.1:47801"                     # local end of the tunnel
ssh = "abp-server"                                 # ssh host alias; omit if url is reachable directly
remote_bind = "127.0.0.1:47800"                    # the remote's interfaces.bind (default shown)
token_file = '%LOCALAPPDATA%\AutoRunners\remote-vega-box.token'   # a copy of the remote's api-token file
enabled = true
```

- `token_file` holds the remote daemon's own `api-token` (read on every call, never logged, never returned by any
  operation). `%NAME%` in the path expands to that environment variable. Put the token there once, for example
  `ssh abp-server "type %LOCALAPPDATA%\AutoRunners\api-token" > <token_file>`.
- Validation (`config_validate`, `config_set`, startup) rejects: a bad or duplicate name, a remote named like this host,
  a `url` that is not http(s), a missing `token_file`, an `ssh` value with spaces or a leading dash, an `ssh` remote whose
  `url` is not a loopback address with a port, a `url` equal to this daemon's own bind or to another remote's.
- The remote host needs nothing but its normal AutoRunners install. Give each host its own `host.name`, its own
  `[budget]` and its own runner roots; runner names are `ar-<host>-<pool>-<n>`, so two hosts never collide on GitHub.
- `[[pool]]` has an optional `host`. Omitted means "the host whose config holds this pool". When set it must equal
  `host.name`, so a config file copied to the wrong machine is refused instead of silently running there.
  `pool_add` with a pool whose `host` names a remote creates the pool on that remote.

## What the local daemon does with a remote

| Need | How |
|---|---|
| See it | `status` carries a `remotes` list (reachable, supervisor, slots busy/total, threads); `fleet` lists every host with pools, threads, RAM and the reason an unreachable one is unreachable; the GUI has a **Fleet** page (F10); events of kind `remote` log reachable/unreachable changes |
| Merge | `status`, `jobs` and `events` accept `host=all` (every reachable host, rows tagged with `host`) |
| Steer | **every** operation accepts `host=<remote>` (CLI `--host vega-box`, REST `?host=vega-box` or `"host"` in the body, MCP/A2A the same parameter). The call is forwarded and `host` is removed. `token_rotate` is never forwarded |
| Pool ops | `pool_set`, `pool_remove`, `start`, `pause`, `resume`, `stop`, `health_check`, `provision` on a pool this host does not have, but exactly one remote does, go to that remote without `host`. A pool on several hosts needs `host` |
| Add/forget | `remote_add`, `remote_remove` (needs `--yes`); a hand edit of `[[remote]]` works too |
| Move | `pool_move` (below) |

### An unreachable remote

Every call to a remote has a timeout (8 s for polls, 2 min for forwarded operations; `provision` waits up to an hour).
Polling runs in its own task and never holds a lock across a request. An unreachable remote shows as
`reachable: false` with its last-known numbers marked `stale`; operations aimed at it fail with
`host 'x' is unreachable: ...`; `host=all` leaves it out; nothing local waits for it. The tunnel is restarted
every 20 s while it is down. If something else already listens on the local port (a tunnel you started yourself)
it is used as is (`link: external`).

### Moving a pool

```
autorunners pool-move --pool tdx-linux --host shivati --to vega-box --yes \
    [--overrides '{"root":"/home/gh-runner/ar/tdx-linux","distro":"Ubuntu-24.04-CI"}'] [--wait-secs 600] [--provision true] [--dry-run true]
```

1. Reads the pool from the source and the config of the target; builds the target's config with the pool added
   (`host` set to the target, `overrides` applied: root, distro, user, memory, threads, ports, env, ...) and asks the
   target's own `config_validate`. A rejection (budget, port overlap, missing distro name) ends the move here.
   `--dry-run` stops after this and shows the target pool.
2. Pauses the pool on the source with drain, so no new job starts; if a slot is still running a job it waits up to
   `wait_secs` (default 0 = refuse at once), then gives up, resumes the pool and changes nothing. Running jobs are never
   cancelled.
3. `pool_remove` on the source (unregisters its offline registrations from GitHub), then `repo_add` on the target if
   it does not know the repo, then `pool_add` on the target. If the target refuses, the pool is put back on the source.
   A pool the owner had paused stays paused.
4. With `provision`, the target gets the pool disabled, runs `provision`, then enables it.

Slot folders on the old host are kept (as with `pool_remove`).

## Operating notes

- Each host has its own `autostart` (scheduled tasks) and its own GUI/CLI; the same `autorunners` CLI controls any host
  from any host that lists it.
- The budget is per host. Moving load to a bigger or idler machine means shrinking the local budget yourself
  (`pool_set`, `config_set`); AutoRunners does not rebalance between hosts.
- Security: the token file is as sensitive as the remote's `api-token`; anyone holding it controls that daemon. The
  tunnel only exposes a loopback port on this machine. Keep `ssh` to host aliases from your own ssh config.
