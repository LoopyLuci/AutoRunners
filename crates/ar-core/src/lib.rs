//! AutoRunners core library.
pub mod agent;
pub mod classify;
pub mod client;
pub mod config;
pub mod mcp;
pub mod model;
pub mod ops;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod config_tests {
    use crate::config::*;
    fn sample() -> Config {
        Config::from_toml(include_str!("../../../config/autorunners.toml")).unwrap()
    }
    #[test]
    fn shipped_config_is_valid_and_within_20_threads() {
        let c = sample();
        assert!(c.validate(24).is_empty(), "{:?}", c.validate(24));
        assert!(c.total_threads() <= 20);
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
}
