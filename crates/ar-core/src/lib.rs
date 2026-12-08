//! AutoRunners core library.
pub mod agent;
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
        Config::from_toml(include_str!("../../../config/autorunners.toml")).unwrap()
    }
    #[test]
    fn shipped_config_is_valid_and_within_12_to_16_threads() {
        let c = sample();
        assert!(c.validate(24).is_empty(), "{:?}", c.validate(24));
        assert!((12..=16).contains(&c.total_threads()), "{}", c.total_threads());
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
}
