//! AutoRunners core library.
pub mod agent;
pub mod alloc;
pub mod classify;
pub mod client;
pub mod config;
pub mod forge;
pub mod mcp;
pub mod model;
pub mod ops;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod config_tests {
    use crate::config::*;
    use std::collections::BTreeSet;
    fn sample() -> Config {
        Config::from_toml(include_str!("../fixtures/reference.toml")).unwrap()
    }
    #[test]
    fn shipped_config_is_valid_and_within_12_to_16_threads() {
        let c = sample();
        assert!(c.validate(24).is_empty(), "{:?}", c.validate(24));
        // total_threads() is the sum of the guaranteed minimums.
        assert!(
            (12..=16).contains(&c.total_threads()),
            "{}",
            c.total_threads()
        );
        assert!(c.allocation.is_dynamic());
        for p in &c.pools {
            let want = if p.id.starts_with("td-") { 2 } else { 1 };
            assert_eq!(p.priority, want, "{}", p.id);
        }
    }
    #[test]
    fn old_configs_without_allocation_keys_still_load_as_dynamic_with_priority_zero() {
        let old = include_str!("../fixtures/reference.toml")
            .lines()
            .filter(|l| {
                !l.starts_with("priority")
                    && !l.starts_with("max_threads_per_runner")
                    && !l.starts_with("mode = \"dynamic\"")
                    && !l.starts_with("tick_secs")
                    && !l.starts_with("[allocation]")
            })
            .collect::<Vec<_>>()
            .join(
                "
",
            );
        let c = Config::from_toml(&old).unwrap();
        assert!(c.validate(24).is_empty(), "{:?}", c.validate(24));
        assert_eq!(c.allocation, Allocation::default());
        assert!(c
            .pools
            .iter()
            .all(|p| p.priority == 0 && p.max_threads_per_runner.is_none()));
    }
    #[test]
    fn allocation_section_round_trips_and_static_is_accepted() {
        let mut c = sample();
        c.allocation.mode = AllocMode::Static;
        c.pools[0].max_threads_per_runner = Some(5);
        let t = c.to_toml().unwrap();
        assert!(t.contains("mode = \"static\""), "{t}");
        assert_eq!(Config::from_toml(&t).unwrap(), c);
    }
    #[test]
    fn max_below_minimum_and_bad_tick_rejected() {
        let mut c = sample();
        c.pools[0].max_threads_per_runner = Some(c.pools[0].threads_per_runner - 1);
        assert!(c
            .validate(24)
            .iter()
            .any(|e| e.contains("max_threads_per_runner")));
        let mut c = sample();
        c.allocation.tick_secs = 0;
        assert!(c.validate(24).iter().any(|e| e.contains("tick_secs")));
    }
    /// Every combination of busy slots on the shipped config: minimums always held, CPUs never shared between busy
    /// slots, never across platforms, and the CPUs AutoRunners can touch stay inside the budget.
    #[test]
    fn dynamic_allocation_on_the_shipped_config_keeps_minimums_and_budget() {
        use crate::alloc::*;
        let c = sample();
        let pools = cpu_pools(&c, 24);
        let n = plan(&c).len();
        for mask in 0u32..(1 << n) {
            let reqs = slot_reqs(&c, {
                let names: Vec<String> = plan(&c).iter().map(|s| s.name.clone()).collect();
                move |nm| {
                    names
                        .iter()
                        .position(|x| x == nm)
                        .is_some_and(|i| mask >> i & 1 == 1)
                }
            });
            let r = allocate(&reqs, &pools, c.budget.max_threads, &Default::default());
            let mut all = BTreeSet::new();
            let mut busy_cpus = BTreeSet::new();
            for s in &reqs {
                let set = &r[&s.id];
                assert!(set.len() as u32 >= s.min());
                let wsl = s.platform == Platform::Wsl;
                if s.busy {
                    for x in set {
                        assert!(busy_cpus.insert((wsl, *x)), "cpu {x} shared by busy slots");
                    }
                    if let Some(m) = s.max {
                        assert!(set.len() as u32 <= m.max(s.min()));
                    }
                }
                let pool = if wsl { &pools.wsl } else { &pools.windows };
                assert!(set.iter().all(|x| pool.contains(x)));
                all.extend(set.iter().map(|x| (wsl, *x)));
            }
            assert!(
                all.len() as u32 <= c.budget.max_threads,
                "mask {mask:b}: {} cpus",
                all.len()
            );
        }
    }
    #[test]
    fn fabric_section_is_optional_and_off_by_default() {
        let c = sample();
        assert!(!c.fabric.enabled);
        assert!(
            !c.to_toml().unwrap().contains("[fabric]"),
            "an untouched section is not written back"
        );
        let on = format!(
            "{}
[fabric]
enabled = true
url = \"http://127.0.0.1:7878\"
",
            c.to_toml().unwrap()
        );
        let c2 = Config::from_toml(&on).unwrap();
        assert!(c2.fabric.enabled && c2.validate(24).is_empty());
        assert!(c2.to_toml().unwrap().contains("[fabric]"));
        let mut bad = c2.clone();
        bad.fabric.url = "ftp://x".into();
        assert!(bad.validate(24).iter().any(|e| e.contains("fabric.url")));
    }
    #[test]
    fn over_budget_rejected() {
        let mut c = sample();
        c.pools[0].count += 10;
        assert!(c.validate(24).iter().any(|e| e.contains("over the budget")
            || e.contains("vCPUs")
            || e.contains("host has")));
    }
    #[test]
    fn plan_has_disjoint_cpus_per_platform() {
        let c = sample();
        let p = plan(&c);
        let mut seen = std::collections::HashSet::new();
        for s in &p {
            let plat = c.pool(&s.pool).unwrap().platform;
            for x in &s.cpus {
                assert!(seen.insert((plat, *x)), "cpu {x} reused");
            }
        }
        let total: usize = p.iter().map(|s| s.cpus.len()).sum();
        assert_eq!(total as u32, c.total_threads());
        // The plan is every slot's guaranteed minimum (its home), and fits the per-platform CPU pools.
        let pools = crate::alloc::cpu_pools(&c, 24);
        for s in &p {
            let pool = if c.pool(&s.pool).unwrap().platform == Platform::Wsl {
                &pools.wsl
            } else {
                &pools.windows
            };
            assert_eq!(
                s.cpus.len() as u32,
                c.pool(&s.pool).unwrap().threads_per_runner
            );
            assert!(
                s.cpus.iter().all(|x| pool.contains(x)),
                "{} outside its CPU pool",
                s.name
            );
        }
    }
    #[test]
    fn probe_mode_has_no_default_labels() {
        let mut c = sample();
        c.pools[0].mode = Mode::Probe;
        let (l, nodef) = c.pools[0].labels_for("shivati", 1);
        assert!(nodef);
        assert!(l.contains(&"autorunners-probe".to_string()));
        assert!(!l.contains(&"self-hosted".to_string()));
    }
    #[test]
    fn overlapping_sccache_port_ranges_rejected() {
        let mut c = sample();
        let lin = c
            .pools
            .iter()
            .find(|p| p.id == "td-linux")
            .unwrap()
            .sccache_port;
        c.pools
            .iter_mut()
            .find(|p| p.id == "td-win")
            .unwrap()
            .sccache_port = lin + 1;
        let errs = c.validate(24);
        assert!(errs.iter().any(|e| e.contains("overlap")), "{errs:?}");
    }
    #[test]
    fn cpu_helpers() {
        assert_eq!(cpu_list(&[3, 4, 5]), "3-5");
        assert_eq!(affinity_mask(&[0, 2]), 5);
    }
    fn devplat_cfg() -> Config {
        let mut c = sample();
        c.repos.push(Repo {
            slug: "devplat-main".into(),
            enabled: true,
            forge: ForgeKind::Devplat,
            url: Some("https://devplat.example".into()),
            credential_file: Some("cred.txt".into()),
            pool: Some("farm".into()),
        });
        for p in &mut c.pools {
            p.repo = "devplat-main".into();
        }
        c.host.devplat_windows = Some(r"C:\tools\devplat.exe".into());
        c.host.devplat_wsl = Some("/usr/local/bin/devplat".into());
        c
    }
    #[test]
    fn github_is_the_default_forge() {
        let c = Config::from_toml(
            "[host]
name=\"h\"
runner_version=\"1\"
[budget]
max_threads=4
max_memory_mb=4096
wsl_vm_processors=4
wsl_vm_memory_mb=4096
[[repo]]
slug=\"a/b\"
",
        )
        .unwrap();
        assert_eq!(c.repos[0].forge, ForgeKind::Github);
        assert!(c.repos[0].url.is_none());
    }
    #[test]
    fn devplat_repo_round_trips_and_validates() {
        let c = devplat_cfg();
        let again = Config::from_toml(&c.to_toml().unwrap()).unwrap();
        assert_eq!(again, c);
        assert_eq!(again.forge_of("devplat-main"), ForgeKind::Devplat);
        let errs = c.validate(24);
        assert!(errs.is_empty(), "{errs:?}");
    }
    #[test]
    fn devplat_repo_needs_url_pool_credential_and_executables() {
        let mut c = devplat_cfg();
        c.repos.last_mut().unwrap().url = Some("ftp://x".into());
        c.repos.last_mut().unwrap().pool = Some("bad name".into());
        c.repos.last_mut().unwrap().credential_file = None;
        let errs = c.validate(24).join(" | ");
        assert!(errs.contains("url must start"), "{errs}");
        assert!(errs.contains("pool must be"), "{errs}");
        assert!(errs.contains("credential_file"), "{errs}");
        let mut c = devplat_cfg();
        c.host.devplat_windows = None;
        c.host.devplat_wsl = Some("relative/devplat".into());
        let errs = c.validate(24).join(" | ");
        assert!(errs.contains("host.devplat_windows"), "{errs}");
        assert!(errs.contains("must be a full path"), "{errs}");
    }
    #[test]
    fn fresh_runner_names_skip_stuck_registrations() {
        let none = BTreeSet::new();
        assert_eq!(
            pick_runner_name("ar-h-smn-linux-1", &none),
            "ar-h-smn-linux-1"
        );
        let mut stuck: BTreeSet<String> = ["ar-h-smn-linux-1".to_string()].into();
        assert_eq!(
            pick_runner_name("ar-h-smn-linux-1", &stuck),
            "ar-h-smn-linux-1.r2"
        );
        stuck.insert("ar-h-smn-linux-1.r2".into());
        assert_eq!(
            pick_runner_name("ar-h-smn-linux-1", &stuck),
            "ar-h-smn-linux-1.r3"
        );
    }
    #[test]
    fn fresh_names_map_back_to_their_slot() {
        assert_eq!(slot_of_runner("ar-h-smn-linux-1.r3"), "ar-h-smn-linux-1");
        assert_eq!(slot_of_runner("ar-h-smn-linux-1"), "ar-h-smn-linux-1");
        assert_eq!(slot_of_runner("ar-h-pool.rx"), "ar-h-pool.rx");
        assert_eq!(slot_of_runner("other-runner"), "other-runner");
    }
    #[test]
    fn labels_follow_the_registered_name() {
        let c = sample();
        let (l, _) = c.pools[0].labels_for_name("h", "ar-h-x-1.r2");
        assert!(l.contains(&"ar-h-x-1.r2".to_string()));
    }

    fn with_remote(f: impl FnOnce(&mut Config)) -> Config {
        let mut c = sample();
        c.remotes.push(Remote {
            name: "vega-box".into(),
            url: "http://127.0.0.1:47801".into(),
            ssh: "abp-server".into(),
            remote_bind: "127.0.0.1:47800".into(),
            token_file: "t.token".into(),
            enabled: true,
        });
        f(&mut c);
        c
    }
    #[test]
    fn configs_without_remotes_or_pool_host_are_unchanged() {
        let c = sample();
        assert!(c.remotes.is_empty());
        assert!(c.pools.iter().all(|p| p.host.is_none()));
        let t = c.to_toml().unwrap();
        assert!(!t.contains("remote") && !t.contains("host = \""));
        assert_eq!(Config::from_toml(&t).unwrap(), c);
    }
    #[test]
    fn a_valid_remote_round_trips() {
        let c = with_remote(|_| {});
        assert!(c.validate(24).is_empty(), "{:?}", c.validate(24));
        let back = Config::from_toml(&c.to_toml().unwrap()).unwrap();
        assert_eq!(back, c);
        assert!(c.remote("VEGA-BOX").is_some());
    }
    #[test]
    fn remote_problems_are_all_reported() {
        let bad = |f: fn(&mut Config), want: &str| {
            let p = with_remote(f).validate(24);
            assert!(p.iter().any(|x| x.contains(want)), "{want}: {p:?}");
        };
        bad(|c| c.remotes[0].name = "Vega Box".into(), "name must be");
        bad(
            |c| c.remotes[0].name = c.host.name.clone(),
            "this host's own name",
        );
        bad(
            |c| c.remotes[0].url = "ftp://x".into(),
            "url must start with http",
        );
        bad(
            |c| c.remotes[0].token_file.clear(),
            "token_file is required",
        );
        bad(
            |c| c.remotes[0].ssh = "-oProxyCommand=x".into(),
            "no leading dash",
        );
        bad(|c| c.remotes[0].ssh = "a b".into(), "no spaces");
        bad(
            |c| c.remotes[0].url = "http://10.0.0.5:47800".into(),
            "loopback",
        );
        bad(|c| c.remotes[0].remote_bind = "47800".into(), "remote_bind");
        bad(
            |c| c.interfaces.bind = "127.0.0.1:47801".into(),
            "own bind address",
        );
        bad(
            |c| {
                let mut r = c.remotes[0].clone();
                r.name = "vega-box".into();
                c.remotes.push(r);
            },
            "duplicate remote",
        );
        bad(
            |c| {
                let mut r = c.remotes[0].clone();
                r.name = "other".into();
                c.remotes.push(r);
            },
            "already used by another remote",
        );
    }
    #[test]
    fn a_remote_without_ssh_may_use_any_http_address() {
        let c = with_remote(|c| {
            c.remotes[0].ssh.clear();
            c.remotes[0].url = "http://100.64.0.9:47800".into();
        });
        assert!(c.validate(24).is_empty(), "{:?}", c.validate(24));
    }
    #[test]
    fn a_pool_host_must_be_this_host() {
        let ok = with_remote(|c| c.pools[0].host = Some(c.host.name.to_uppercase()));
        assert!(ok.validate(24).is_empty());
        let bad = with_remote(|c| c.pools[0].host = Some("vega-box".into()));
        let p = bad.validate(24);
        assert!(p.iter().any(|x| x.contains("pool_move")), "{p:?}");
        let bad = with_remote(|c| c.pools[0].host = Some("ghost".into()));
        assert!(bad.validate(24).iter().any(|x| x.contains("not this host")));
    }
    #[test]
    fn every_op_but_the_fleet_ones_takes_a_host() {
        for o in crate::ops::ops() {
            let has = o.params["properties"].get("host").is_some();
            let fleet_only = ["fleet", "remote_add", "remote_remove"].contains(&o.name);
            assert_eq!(has, !fleet_only, "{}", o.name);
        }
    }
}
