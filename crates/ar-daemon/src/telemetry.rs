//! Telemetry sampler: host CPU/RAM, per-slot CPU (threads-worth) and memory, WSL VM, sccache hit rates.
use crate::daemon::D;
use ar_core::config::Platform;
use ar_core::model::{SccacheStats, SlotState, SlotThreads, Telemetry};
use chrono::Utc;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub async fn run(d: D) {
    let mut sys = sysinfo::System::new();
    let mut wsl_prev: BTreeMap<String, (u64, Instant)> = BTreeMap::new();
    let mut tick: u64 = 0;
    tokio::spawn(sccache_loop(d.clone()));
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        tick += 1;
        sys.refresh_cpu_usage();
        sys.refresh_memory();
        let cfg = d.cfg.read().clone();
        let mut t = Telemetry {
            at: Some(Utc::now()),
            host_cpu_percent: sys.global_cpu_usage() as f64,
            host_threads: d.host_cpus,
            host_mem_used_mb: sys.used_memory() as f64 / 1048576.0,
            host_mem_total_mb: sys.total_memory() as f64 / 1048576.0,
            thread_budget: cfg.budget.max_threads,
            memory_budget_mb: cfg.budget.max_memory_mb,
            ..Default::default()
        };
        let old = d.telemetry.read().clone();
        t.wsl_vm_cpus = old.wsl_vm_cpus;
        t.wsl_vm_mem_total_mb = old.wsl_vm_mem_total_mb;
        t.wsl_vm_mem_avail_mb = old.wsl_vm_mem_avail_mb;
        let slots: Vec<_> = d.slots.read().values().cloned().collect();
        // Windows slots: job object accounting.
        #[cfg(windows)]
        {
            let need_pids = slots.iter().any(|s| s.job.lock().is_some());
            if need_pids {
                sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
            }
            for s in &slots {
                let job = s.job.lock().clone();
                if let Some(j) = job {
                    let (cpu, _) = j.accounting();
                    let mut p = s.cpu_prev.lock();
                    let dt = p.1.elapsed().as_secs_f64();
                    let threads = if p.0 > 0 && dt > 0.0 {
                        ((cpu - p.0) as f64 / 1e7) / dt
                    } else {
                        0.0
                    };
                    *p = (cpu, Instant::now());
                    let mem: u64 = j
                        .pids()
                        .iter()
                        .filter_map(|pid| {
                            sys.process(sysinfo::Pid::from_u32(*pid))
                                .map(|x| x.memory())
                        })
                        .sum();
                    let (aff, jm, fl) = j.limits();
                    let cpus: Vec<u32> = (0..64).filter(|b| aff & (1u64 << b) != 0).collect();
                    let mut st = s.status.write();
                    st.cpu_percent = threads.max(0.0) * 100.0;
                    st.memory_mb = mem as f64 / 1048576.0;
                    st.enforced = Some(format!("Windows job object: affinity mask 0x{aff:x} = CPUs {} ({} threads), job memory limit {} MB, flags 0x{fl:x}, {} processes", ar_core::config::cpu_list(&cpus), cpus.len(), jm / 1048576, j.pids().len()));
                } else if s.ctx.read().pool.platform == Platform::Windows {
                    let mut st = s.status.write();
                    st.cpu_percent = 0.0;
                    st.memory_mb = 0.0;
                    st.enforced = None;
                }
            }
        }
        // WSL slots: cgroup counters, one wsl.exe call per distro every 4 s.
        if tick.is_multiple_of(2) {
            let mut by_distro: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for s in &slots {
                let c = s.ctx.read();
                if c.pool.platform == Platform::Wsl {
                    by_distro
                        .entry(c.distro().to_string())
                        .or_default()
                        .push(c.unit());
                }
            }
            for (distro, units) in by_distro {
                let mut args = vec!["/opt/autorunners/slot.sh", "stats"];
                for u in &units {
                    args.push(u);
                }
                if let Ok((_, o)) = crate::backend::wsl(&distro, "root", &args, None, 20).await {
                    for l in o.lines() {
                        let f: Vec<&str> = l.split_whitespace().collect();
                        if f.first() == Some(&"vm") && f.len() >= 4 {
                            t.wsl_vm_cpus = f[1].parse().unwrap_or(0);
                            t.wsl_vm_mem_total_mb = f[2].parse::<f64>().unwrap_or(0.0) / 1024.0;
                            t.wsl_vm_mem_avail_mb = f[3].parse::<f64>().unwrap_or(0.0) / 1024.0;
                            continue;
                        }
                        if f.len() < 4 {
                            continue;
                        }
                        let (u, mem, cpu) = (
                            f[0].to_string(),
                            f[1].parse::<u64>().unwrap_or(0),
                            f[2].parse::<u64>().unwrap_or(0),
                        );
                        let threads = match wsl_prev.get(&u) {
                            Some((pc, pt)) if cpu >= *pc => {
                                ((cpu - pc) as f64 / 1e6) / pt.elapsed().as_secs_f64()
                            }
                            _ => 0.0,
                        };
                        wsl_prev.insert(u.clone(), (cpu, Instant::now()));
                        if let Some(s) = slots.iter().find(|s| s.ctx.read().unit() == u) {
                            let mut st = s.status.write();
                            st.cpu_percent = threads * 100.0;
                            st.memory_mb = mem as f64 / 1048576.0;
                            st.enforced = if f[3] == "1" && f.len() >= 7 {
                                Some(format!("cgroup {u}.scope: memory.max {} MB, CPU affinity {} , {} processes", f[4].parse::<u64>().map(|x| (x / 1048576).to_string()).unwrap_or(f[4].to_string()), f[5], f[6]))
                            } else {
                                None
                            };
                        }
                    }
                }
            }
        }
        t.sccache = d.sccache.read().values().cloned().collect();
        t.allocation_mode = if cfg.allocation.is_dynamic() {
            "dynamic"
        } else {
            "static"
        }
        .into();
        // Distinct CPUs the active slots may use (lent CPUs are counted once, so this never passes the budget).
        let mut union: std::collections::BTreeSet<(bool, u32)> = Default::default();
        for s in &slots {
            let st = s.status.read();
            t.slot_threads.push(SlotThreads {
                slot: st.name.clone(),
                pool: st.pool.clone(),
                threads: st.threads,
                threads_min: st.threads_min,
                busy: st.state == SlotState::Busy,
            });
            if !matches!(
                st.state,
                SlotState::Stopped
                    | SlotState::Paused
                    | SlotState::Quarantined
                    | SlotState::Suspended
            ) {
                let wsl = s.ctx.read().pool.platform == Platform::Wsl;
                union.extend(s.live.read().iter().map(|c| (wsl, *c)));
            }
            t.runner_cpu_threads += st.cpu_percent / 100.0;
            t.runner_mem_mb += st.memory_mb;
        }
        t.threads_allocated = union.len() as u32;
        *d.telemetry.write() = t.clone();
        let _ = d.tele_tx.send(t);
        // Clock-jump watchdog lives in power.rs.
    }
}

/// sccache hit rates every 30 s, in their own task: each probe is a wsl.exe / process call (up to 20 s), and running them
/// inside the 2 s sampler delayed the telemetry stream.
async fn sccache_loop(d: D) {
    loop {
        tokio::time::sleep(Duration::from_secs(30)).await;
        let slots: Vec<_> = d.slots.read().values().cloned().collect();
        // sccache hit rates every 30 s, only from servers that are running inside a slot (never starts one).
        let mut agg: BTreeMap<String, SccacheStats> = BTreeMap::new();
        for s in &slots {
            let st = s.status.read().clone();
            if !matches!(st.state, SlotState::Idle | SlotState::Busy) {
                continue;
            }
            let c = s.ctx.read().clone();
            if !c.pool.sccache {
                continue;
            }
            let json = match c.pool.platform {
                Platform::Wsl => crate::backend::wsl(
                    c.distro(),
                    "root",
                    &[
                        "/opt/autorunners/slot.sh",
                        "sccache-stats",
                        c.user(),
                        c.env().get("SCCACHE_DIR").unwrap(),
                        &c.sccache_port().to_string(),
                    ],
                    None,
                    20,
                )
                .await
                .ok()
                .map(|x| x.1),
                Platform::Windows => {
                    let env = c.env();
                    let mut cmd = tokio::process::Command::new(env.get("RUSTC_WRAPPER").unwrap());
                    cmd.args(["--show-stats", "--stats-format", "json"])
                        .envs(&env)
                        .current_dir(env.get("SCCACHE_DIR").unwrap());
                    crate::github::hidden(&mut cmd);
                    tokio::time::timeout(Duration::from_secs(15), cmd.output())
                        .await
                        .ok()
                        .and_then(|o| o.ok())
                        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
                }
            };
            if let Some(v) =
                json.and_then(|j| serde_json::from_str::<serde_json::Value>(j.trim()).ok())
            {
                let sum = |x: &serde_json::Value| -> u64 {
                    x["counts"]
                        .as_object()
                        .map(|m| m.values().filter_map(|v| v.as_u64()).sum())
                        .unwrap_or(0)
                };
                let stats = &v["stats"];
                let hits = sum(&stats["cache_hits"]);
                let misses = sum(&stats["cache_misses"]);
                let e = agg
                    .entry(c.pool.id.clone())
                    .or_insert_with(|| SccacheStats {
                        pool: c.pool.id.clone(),
                        ..Default::default()
                    });
                e.requests += stats["compile_requests"].as_u64().unwrap_or(0);
                e.hits += hits;
                e.misses += misses;
                e.cache_size_mb += v["cache_size"].as_f64().unwrap_or(0.0) / 1048576.0;
            }
        }
        for e in agg.values_mut() {
            e.hit_rate = if e.hits + e.misses > 0 {
                e.hits as f64 / (e.hits + e.misses) as f64
            } else {
                0.0
            };
        }
        let mut cur = d.sccache.write();
        for (k, v) in agg {
            cur.insert(k, v);
        }
        let snapshot = cur.clone();
        drop(cur);
        // Persist last-known stats so a supervisor restart doesn't zero the display
        // before the first probe of the (restarted) servers lands.
        if let Ok(s) = serde_json::to_string(&snapshot) {
            let tmp = d.data.join("sccache-state.tmp");
            if std::fs::write(&tmp, s).is_ok() {
                let _ = std::fs::rename(&tmp, d.data.join("sccache-state.json"));
            }
        }
    }
}

/// JSON snapshot of a pool's last-probed sccache stats (null when never probed), attached to job-end events.
pub(crate) fn sccache_snapshot_value(stats: Option<&SccacheStats>) -> serde_json::Value {
    match stats {
        Some(s) => serde_json::to_value(s).unwrap_or(serde_json::Value::Null),
        None => serde_json::Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_serializes_stats() {
        let s = SccacheStats {
            pool: "td-linux".into(),
            requests: 12,
            hits: 3,
            misses: 9,
            hit_rate: 0.25,
            cache_size_mb: 42.5,
        };
        let v = sccache_snapshot_value(Some(&s));
        assert_eq!(v["pool"], "td-linux");
        assert_eq!(v["requests"].as_u64(), Some(12));
        assert_eq!(v["hit_rate"].as_f64(), Some(0.25));
    }

    #[test]
    fn snapshot_none_is_null() {
        assert_eq!(sccache_snapshot_value(None), serde_json::Value::Null);
    }
}
