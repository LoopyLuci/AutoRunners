//! Dynamic thread allocation: a pure function from "which slots are busy" to "which CPUs each slot may use".
//!
//! Model (see docs/THREADS.md):
//! - Every slot has a *home*: its guaranteed minimum (`threads_per_runner`) as a fixed, disjoint CPU set.
//! - A busy slot always holds its whole home. Homes of slots that are not busy are *lent*: busy slots on the same
//!   platform may use them. CPUs never cross platforms (Windows host CPUs vs WSL VM vCPUs are different pools).
//! - On top of lending there is a global spare budget `max_threads - sum(minimums)`, which may be used on CPUs
//!   that are in no slot's home (inside the platform's CPU pool). Lent CPUs cost nothing, so the number of
//!   distinct CPUs AutoRunners can touch never exceeds `max_threads`.
//! - Extra CPUs are shared between busy slots by weight (priority), ties evenly, never past a slot's maximum.
//! - A slot that goes busy gets its home back on the next call: homes are never given to another busy slot.
//! - Idle slots keep their home set (their listener sits there; lent CPUs are shared with borrowers).
use crate::config::{plan, Config, Platform};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq)]
pub struct SlotReq {
    pub id: String,
    pub platform: Platform,
    /// Running a job. Anything else (idle, paused, starting, ...) lends its home.
    pub busy: bool,
    /// Higher gets a larger share of the lent threads.
    pub priority: i32,
    /// Most threads this slot may hold (None: only the CPU pools limit it).
    pub max: Option<u32>,
    /// The guaranteed minimum as CPU ids; its length is the slot's minimum.
    pub home: Vec<u32>,
}
impl SlotReq {
    pub fn min(&self) -> u32 {
        self.home.len() as u32
    }
}

/// CPUs each platform may use: Windows host logical CPUs and WSL VM vCPUs (separate id spaces).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CpuPools {
    pub windows: Vec<u32>,
    pub wsl: Vec<u32>,
}
impl CpuPools {
    fn of(&self, p: Platform) -> &[u32] {
        match p {
            Platform::Windows => &self.windows,
            Platform::Wsl => &self.wsl,
        }
    }
}

/// The CPU pools of a config on a host with `host_cpus` logical CPUs (0 = unknown: homes only).
/// Windows: `windows_cpu_base` up to the host's last CPU (never past 63, the job-object mask width).
/// WSL: vCPUs `0..wsl_vm_processors`.
pub fn cpu_pools(cfg: &Config, host_cpus: u32) -> CpuPools {
    let base = cfg.budget.windows_cpu_base;
    let win_homes: u32 = plan(cfg)
        .iter()
        .filter(|s| cfg.pool(&s.pool).map(|p| p.platform) == Some(Platform::Windows))
        .map(|s| s.cpus.len() as u32)
        .sum();
    let end = host_cpus.max(base + win_homes).min(64);
    CpuPools {
        windows: (base..end).collect(),
        wsl: (0..cfg.budget.wsl_vm_processors.min(64)).collect(),
    }
}

/// One request per planned slot; `busy(name)` says whether the slot is running a job.
pub fn slot_reqs(cfg: &Config, busy: impl Fn(&str) -> bool) -> Vec<SlotReq> {
    plan(cfg)
        .into_iter()
        .filter_map(|s| {
            let p = cfg.pool(&s.pool)?;
            Some(SlotReq {
                busy: busy(&s.name),
                id: s.name,
                platform: p.platform,
                priority: p.priority,
                max: p.max_threads_per_runner,
                home: s.cpus,
            })
        })
        .collect()
}

/// The CPU set of every slot. `prev` is the previous result: CPUs a slot already holds stay with it when
/// possible, so a rebalance moves as few CPUs as it can.
pub fn allocate(
    slots: &[SlotReq],
    pools: &CpuPools,
    max_threads: u32,
    prev: &BTreeMap<String, Vec<u32>>,
) -> BTreeMap<String, Vec<u32>> {
    let mut out: BTreeMap<String, Vec<u32>> = slots
        .iter()
        .map(|s| {
            let mut h = s.home.clone();
            h.sort_unstable();
            h.dedup();
            (s.id.clone(), h)
        })
        .collect();
    let total_min: u32 = slots.iter().map(|s| s.min()).sum();
    let mut budget = max_threads.saturating_sub(total_min);
    // Weights relative to the lowest busy priority, so equal priorities share evenly.
    let pmin = slots
        .iter()
        .filter(|s| s.busy)
        .map(|s| s.priority as i64)
        .min()
        .unwrap_or(0);
    let weight = |s: &SlotReq| (s.priority as i64 - pmin + 1) as u64;

    struct Plat {
        lent: Vec<u32>,
        spare: Vec<u32>,
        used: u32,
    }
    let mut plats: BTreeMap<u8, Plat> = BTreeMap::new();
    let key = |p: Platform| match p {
        Platform::Windows => 0u8,
        Platform::Wsl => 1u8,
    };
    for p in [Platform::Windows, Platform::Wsl] {
        let homes: BTreeSet<u32> = slots
            .iter()
            .filter(|s| s.platform == p)
            .flat_map(|s| s.home.iter().copied())
            .collect();
        let lent: BTreeSet<u32> = slots
            .iter()
            .filter(|s| s.platform == p && !s.busy)
            .flat_map(|s| s.home.iter().copied())
            .collect();
        let spare: Vec<u32> = pools
            .of(p)
            .iter()
            .copied()
            .filter(|c| !homes.contains(c))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        plats.insert(
            key(p),
            Plat {
                lent: lent.into_iter().collect(),
                spare,
                used: 0,
            },
        );
    }

    // 1. How many extra threads each busy slot gets: one at a time to the slot with the smallest
    //    extra/weight, while its platform still has a lent CPU or (budget and a spare CPU) left.
    let busy: Vec<usize> = (0..slots.len()).filter(|i| slots[*i].busy).collect();
    let mut extra: BTreeMap<usize, u32> = busy.iter().map(|i| (*i, 0)).collect();
    loop {
        let mut pick: Option<usize> = None;
        for &i in &busy {
            let s = &slots[i];
            let cap = s.max.unwrap_or(u32::MAX).saturating_sub(s.min());
            if extra[&i] >= cap {
                continue;
            }
            let pl = &plats[&key(s.platform)];
            let (lent, spare) = (pl.lent.len() as u32, pl.spare.len() as u32);
            let ok = pl.used < lent || (budget > 0 && pl.used < lent + spare);
            if !ok {
                continue;
            }
            pick = Some(match pick {
                None => i,
                Some(b) => {
                    // extra_i / w_i < extra_b / w_b  <=>  extra_i * w_b < extra_b * w_i
                    let (wi, wb) = (weight(s), weight(&slots[b]));
                    let (li, lb) = (extra[&i] as u64 * wb, extra[&b] as u64 * wi);
                    if li < lb || (li == lb && wi > wb) {
                        i
                    } else {
                        b
                    }
                }
            });
        }
        let Some(i) = pick else { break };
        let pl = plats.get_mut(&key(slots[i].platform)).unwrap();
        pl.used += 1;
        if pl.used > pl.lent.len() as u32 {
            budget -= 1;
        }
        *extra.get_mut(&i).unwrap() += 1;
    }

    // 2. Which CPUs: per platform, lent CPUs first, then spare; CPUs already held stay put.
    for p in [Platform::Windows, Platform::Wsl] {
        let pl = &plats[&key(p)];
        let who: Vec<usize> = busy
            .iter()
            .copied()
            .filter(|i| slots[*i].platform == p && extra[i] > 0)
            .collect();
        if who.is_empty() {
            continue;
        }
        let held = |c: &u32| {
            who.iter()
                .any(|i| prev.get(&slots[*i].id).is_some_and(|v| v.contains(c)))
        };
        let take_lent = (pl.used as usize).min(pl.lent.len());
        let take_spare = pl.used as usize - take_lent;
        let pick = |from: &[u32], n: usize| -> Vec<u32> {
            let mut v: Vec<u32> = from.to_vec();
            v.sort_by_key(|c| (!held(c), *c));
            v.truncate(n);
            v
        };
        let mut chosen: BTreeSet<u32> = pick(&pl.lent, take_lent).into_iter().collect();
        chosen.extend(pick(&pl.spare, take_spare));
        let mut got: BTreeMap<usize, Vec<u32>> = BTreeMap::new();
        // Keep what a slot already holds.
        for &i in &who {
            let mut keep: Vec<u32> = prev
                .get(&slots[i].id)
                .map(|v| v.iter().copied().filter(|c| chosen.contains(c)).collect())
                .unwrap_or_default();
            keep.sort_unstable();
            keep.truncate(extra[&i] as usize);
            for c in &keep {
                chosen.remove(c);
            }
            got.insert(i, keep);
        }
        // Fill the rest, nearest to the slot's home first.
        for &i in &who {
            let need = extra[&i] as usize - got[&i].len();
            let mut cand: Vec<u32> = chosen.iter().copied().collect();
            cand.sort_by_key(|c| {
                let d = slots[i]
                    .home
                    .iter()
                    .map(|h| h.abs_diff(*c))
                    .min()
                    .unwrap_or(0);
                (d, *c)
            });
            for c in cand.into_iter().take(need) {
                chosen.remove(&c);
                got.get_mut(&i).unwrap().push(c);
            }
        }
        for (i, v) in got {
            let set = out.get_mut(&slots[i].id).unwrap();
            set.extend(v);
            set.sort_unstable();
            set.dedup();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(id: &str, platform: Platform, busy: bool, prio: i32, home: &[u32]) -> SlotReq {
        SlotReq {
            id: id.into(),
            platform,
            busy,
            priority: prio,
            max: None,
            home: home.to_vec(),
        }
    }
    fn pools() -> CpuPools {
        CpuPools {
            windows: (12..24).collect(),
            wsl: (0..12).collect(),
        }
    }
    /// The shipped shape: 3 WSL slots of 3 (0-8), 2 Windows slots of 3 (12-17).
    fn fleet(busy: [bool; 5], prio: [i32; 5]) -> Vec<SlotReq> {
        let w = Platform::Wsl;
        let n = Platform::Windows;
        vec![
            req("a", w, busy[0], prio[0], &[0, 1, 2]),
            req("b", w, busy[1], prio[1], &[3, 4, 5]),
            req("c", w, busy[2], prio[2], &[6, 7, 8]),
            req("d", n, busy[3], prio[3], &[12, 13, 14]),
            req("e", n, busy[4], prio[4], &[15, 16, 17]),
        ]
    }
    fn run(slots: &[SlotReq], max: u32) -> BTreeMap<String, Vec<u32>> {
        allocate(slots, &pools(), max, &BTreeMap::new())
    }

    /// The invariants that must hold for every input.
    fn check(slots: &[SlotReq], pools: &CpuPools, max: u32, r: &BTreeMap<String, Vec<u32>>) {
        let total_min: u32 = slots.iter().map(|s| s.min()).sum();
        let mut union: BTreeSet<(u8, u32)> = BTreeSet::new();
        for p in [Platform::Windows, Platform::Wsl] {
            let mut seen = BTreeSet::new();
            for s in slots.iter().filter(|s| s.platform == p) {
                let set = &r[&s.id];
                // Always at least the minimum, always containing the home (idle: exactly the home).
                assert!(set.len() as u32 >= s.min(), "{}: {set:?}", s.id);
                assert!(
                    s.home.iter().all(|h| set.contains(h)),
                    "{} lost its home",
                    s.id
                );
                if !s.busy {
                    assert_eq!(set.len() as u32, s.min(), "idle {} grew", s.id);
                } else {
                    assert!(set.len() as u32 <= s.max.unwrap_or(u32::MAX).max(s.min()));
                    for c in set {
                        assert!(
                            pools.of(p).contains(c) || s.home.contains(c),
                            "{} uses {c} outside its platform pool",
                            s.id
                        );
                        // Busy slots never overlap each other.
                        assert!(seen.insert(*c), "cpu {c} given to two busy slots");
                    }
                }
                union.extend(set.iter().map(|c| ((p == Platform::Wsl) as u8, *c)));
            }
        }
        if total_min <= max {
            assert!(
                union.len() as u32 <= max,
                "{} cpus touched, budget {max}",
                union.len()
            );
        }
    }

    #[test]
    fn all_busy_gets_exactly_the_minimum_plus_spare_budget() {
        let s = fleet([true; 5], [0; 5]);
        let r = run(&s, 16);
        check(&s, &pools(), 16, &r);
        let total: usize = r.values().map(|v| v.len()).sum();
        assert_eq!(total, 16, "15 minimum + 1 spare");
        // With max_threads == sum of minimums nobody gets more.
        let r = run(&s, 15);
        for x in &s {
            assert_eq!(r[&x.id], x.home);
        }
    }

    #[test]
    fn idle_threads_are_lent_on_the_same_platform_only() {
        let s = fleet([true, false, false, false, false], [0; 5]);
        let r = run(&s, 16);
        check(&s, &pools(), 16, &r);
        // a holds its home plus everything on the WSL side (b, c lent) plus the spare thread: 9 CPUs + spare 1.
        let a = &r["a"];
        assert!(a.len() >= 9, "{a:?}");
        assert!(
            a.iter().all(|c| *c < 12),
            "WSL slot got a Windows CPU: {a:?}"
        );
        // Windows slots stay on their homes (idle).
        assert_eq!(r["d"], vec![12, 13, 14]);
        let s = fleet([false, false, false, true, false], [0; 5]);
        let r = run(&s, 16);
        check(&s, &pools(), 16, &r);
        assert!(r["d"].iter().all(|c| *c >= 12), "{:?}", r["d"]);
        assert!(r["d"].len() >= 6);
    }

    #[test]
    fn total_never_exceeds_the_budget_even_with_spare_cpus() {
        // Only one slot busy: it can borrow 6 + spare 1 = 10 total. Not 12 (the whole VM).
        let s = fleet([true, false, false, false, false], [0; 5]);
        let r = run(&s, 16);
        assert_eq!(r["a"].len(), 3 + 6 + 1);
        let r = run(&s, 15);
        assert_eq!(r["a"].len(), 9);
        // A tight budget still gives every busy slot its minimum.
        let s = fleet([true; 5], [0; 5]);
        let r = run(&s, 10);
        check(&s, &pools(), 10, &r);
        assert!(r.values().all(|v| v.len() == 3));
    }

    #[test]
    fn extra_threads_follow_priority_weights_and_ties_split_evenly() {
        // d and e busy, a/b/c idle: only the Windows side matters. Spare windows CPUs 18..23, budget 1 -> make it bigger.
        let s = fleet([false, false, false, true, true], [0; 5]);
        let r = run(&s, 21); // spare budget 21 - 15 = 6
        check(&s, &pools(), 21, &r);
        assert_eq!(r["d"].len(), r["e"].len(), "equal priority splits evenly");
        assert_eq!(r["d"].len() + r["e"].len(), 12);
        // 2:1 weights (priority 2 vs 1) -> 4 + 2 of the 6 extras.
        let s = fleet([false, false, false, true, true], [0, 0, 0, 2, 1]);
        let r = run(&s, 21);
        check(&s, &pools(), 21, &r);
        assert_eq!((r["d"].len(), r["e"].len()), (3 + 4, 3 + 2));
        // A much higher priority takes nearly everything but the lower one keeps its minimum.
        let s = fleet([false, false, false, true, true], [0, 0, 0, 10, 0]);
        let r = run(&s, 21);
        assert!(r["d"].len() > r["e"].len() && r["e"].len() >= 3);
    }

    #[test]
    fn max_threads_per_slot_is_respected_and_the_rest_flows_on() {
        let mut s = fleet([true, true, false, false, false], [0; 5]);
        s[0].max = Some(4);
        let r = run(&s, 16);
        check(&s, &pools(), 16, &r);
        assert_eq!(r["a"].len(), 4);
        // b takes what a may not: c's lent home and the spare thread (3 + 1 extra threads in all, a took 1).
        assert_eq!(r["b"].len(), 3 + 3);
        // max equal to min = static for that slot.
        let mut s = fleet([true, false, false, false, false], [0; 5]);
        s[0].max = Some(3);
        assert_eq!(run(&s, 16)["a"], vec![0, 1, 2]);
    }

    #[test]
    fn a_slot_that_turns_busy_gets_its_home_back() {
        let prev = {
            let s = fleet([true, false, false, false, false], [0; 5]);
            run(&s, 16)
        };
        assert!(prev["a"].contains(&3) && prev["a"].contains(&6));
        let s = fleet([true, true, false, false, false], [0; 5]);
        let r = allocate(&s, &pools(), 16, &prev);
        check(&s, &pools(), 16, &r);
        assert!([3, 4, 5].iter().all(|c| r["b"].contains(c)), "{:?}", r["b"]);
        assert!(
            ![3, 4, 5].iter().any(|c| r["a"].contains(c)),
            "a still holds b's home: {:?}",
            r["a"]
        );
        // a keeps what it can: its home and the two lent CPUs it already held (the lowest ones).
        assert!(r["a"].contains(&6) && r["a"].contains(&7), "{:?}", r["a"]);
    }

    #[test]
    fn rebalancing_unchanged_input_moves_nothing() {
        let s = fleet([true, false, true, false, true], [2, 2, 1, 2, 1]);
        let first = run(&s, 16);
        let again = allocate(&s, &pools(), 16, &first);
        assert_eq!(first, again);
    }

    #[test]
    fn nothing_busy_means_everyone_sits_on_their_home() {
        let s = fleet([false; 5], [0; 5]);
        let r = run(&s, 16);
        for x in &s {
            assert_eq!(r[&x.id], x.home);
        }
    }

    #[test]
    fn every_busy_pattern_and_priority_mix_keeps_the_invariants() {
        let prios = [[0; 5], [2, 2, 1, 2, 1], [5, 0, 3, 0, 9], [-2, 4, 4, -2, 0]];
        for mask in 0u32..32 {
            let busy = [0, 1, 2, 3, 4].map(|b| mask >> b & 1 == 1);
            for prio in prios {
                for max in [15, 16, 18, 24] {
                    let mut s = fleet(busy, prio);
                    if mask % 3 == 0 {
                        s[1].max = Some(5);
                    }
                    let mut prev = BTreeMap::new();
                    // Walk a few rebalances so "previous" is realistic, including a pattern change.
                    for round in 0..3 {
                        let r = allocate(&s, &pools(), max, &prev);
                        check(&s, &pools(), max, &r);
                        prev = r;
                        if round == 0 {
                            for x in s.iter_mut() {
                                x.busy = !x.busy;
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn shipped_config_pools_cover_every_home() {
        let c = Config::from_toml(include_str!("../../../config/autorunners.toml")).unwrap();
        let p = cpu_pools(&c, 24);
        for s in plan(&c) {
            let plat = c.pool(&s.pool).unwrap().platform;
            let pool = p.of(plat);
            assert!(
                s.cpus.iter().all(|x| pool.contains(x)),
                "{} home outside its pool",
                s.name
            );
        }
        assert_eq!(p.wsl, (0..12).collect::<Vec<_>>());
        assert_eq!(p.windows, (12..24).collect::<Vec<_>>());
        // Unknown host size: Windows pool is just the homes.
        assert_eq!(cpu_pools(&c, 0).windows.len(), 6);
    }

    #[test]
    fn slot_reqs_carry_pool_priority_and_max() {
        let mut c = Config::from_toml(include_str!("../../../config/autorunners.toml")).unwrap();
        c.pools[0].max_threads_per_runner = Some(6);
        let r = slot_reqs(&c, |n| n.ends_with("td-linux-1"));
        let td = r.iter().find(|s| s.id.ends_with("td-linux-1")).unwrap();
        assert!(td.busy && td.max == Some(6) && td.priority == c.pools[0].priority);
        assert!(r.iter().filter(|s| s.busy).count() == 1);
    }
}
