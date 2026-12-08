//! Persistent event log, job history and recovery ledger (JSON lines + one state file in the data dir).
use ar_core::model::{Event, JobRecord};
use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::broadcast;

pub struct Events {
    path: PathBuf,
    ring: Mutex<VecDeque<Event>>,
    next: AtomicU64,
    pub tx: broadcast::Sender<Event>,
}
impl Events {
    pub fn open(path: PathBuf) -> Self {
        let mut ring = VecDeque::new();
        let mut next = 1;
        if let Ok(s) = std::fs::read_to_string(&path) {
            for l in s
                .lines()
                .rev()
                .take(5000)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
            {
                if let Ok(e) = serde_json::from_str::<Event>(l) {
                    next = next.max(e.id + 1);
                    ring.push_back(e);
                }
            }
        }
        let (tx, _) = broadcast::channel(1024);
        Self {
            path,
            ring: Mutex::new(ring),
            next: AtomicU64::new(next),
            tx,
        }
    }
    pub fn emit(
        &self,
        kind: &str,
        level: &str,
        slot: Option<&str>,
        message: impl Into<String>,
        data: serde_json::Value,
    ) -> Event {
        let e = Event {
            id: self.next.fetch_add(1, Ordering::SeqCst),
            at: Utc::now(),
            kind: kind.into(),
            level: level.into(),
            slot: slot.map(String::from),
            message: message.into(),
            data,
        };
        match level {
            "error" => tracing::error!(kind, slot = ?e.slot, "{}", e.message),
            "warn" => tracing::warn!(kind, slot = ?e.slot, "{}", e.message),
            _ => tracing::info!(kind, slot = ?e.slot, "{}", e.message),
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = writeln!(f, "{}", serde_json::to_string(&e).unwrap());
        }
        let mut r = self.ring.lock();
        r.push_back(e.clone());
        while r.len() > 5000 {
            r.pop_front();
        }
        let _ = self.tx.send(e.clone());
        e
    }
    pub fn list(&self, since: u64, kind: Option<&str>, limit: usize) -> Vec<Event> {
        let r = self.ring.lock();
        let v: Vec<Event> = r
            .iter()
            .filter(|e| e.id > since && kind.map(|k| e.kind == k).unwrap_or(true))
            .cloned()
            .collect();
        let skip = v.len().saturating_sub(limit);
        v[skip..].to_vec()
    }
    pub fn last_of(&self, kind: &str) -> Option<Event> {
        self.ring
            .lock()
            .iter()
            .rev()
            .find(|e| e.kind == kind)
            .cloned()
    }
}

/// Finished-job counts per slot (the ledger is the durable history; status counters are in-memory).
pub fn count_finished_by_slot(records: &[JobRecord]) -> std::collections::BTreeMap<String, u64> {
    let mut m = std::collections::BTreeMap::new();
    for j in records {
        if j.finished.is_some() {
            *m.entry(j.slot.clone()).or_insert(0) += 1;
        }
    }
    m
}

pub struct Jobs {
    path: PathBuf,
    pub list: Mutex<Vec<JobRecord>>,
}
impl Jobs {
    pub fn open(path: PathBuf) -> Self {
        let mut list = vec![];
        if let Ok(s) = std::fs::read_to_string(&path) {
            for l in s.lines() {
                if let Ok(j) = serde_json::from_str::<JobRecord>(l) {
                    list.push(j);
                }
            }
        }
        // keep the last record per (slot, started)
        let mut seen = std::collections::HashMap::new();
        for (i, j) in list.iter().enumerate() {
            seen.insert((j.slot.clone(), j.started), i);
        }
        let mut idx: Vec<usize> = seen.into_values().collect();
        idx.sort();
        let list: Vec<JobRecord> = idx.into_iter().map(|i| list[i].clone()).collect();
        let skip = list.len().saturating_sub(5000);
        Self {
            path,
            list: Mutex::new(list[skip..].to_vec()),
        }
    }
    pub fn upsert(&self, j: JobRecord) {
        let mut l = self.list.lock();
        if let Some(x) = l
            .iter_mut()
            .rev()
            .find(|x| x.slot == j.slot && x.started == j.started)
        {
            *x = j.clone();
        } else {
            l.push(j.clone());
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = writeln!(f, "{}", serde_json::to_string(&j).unwrap());
        }
    }
    /// Finished-job counts per slot, for seeding status counters at startup.
    pub fn count_by_slot(&self) -> std::collections::BTreeMap<String, u64> {
        count_finished_by_slot(&self.list.lock())
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Killed {
    pub runner: String,
    pub job: String,
    pub at: DateTime<Utc>,
    pub why: String,
}
/// Is there a supervisor-kill entry for this runner + job within 30 minutes of the job's completion?
pub fn killed_by_us(
    killed: &[Killed],
    runner: &str,
    job: &str,
    done: Option<DateTime<Utc>>,
) -> bool {
    killed.iter().any(|k| {
        k.runner == ar_core::config::slot_of_runner(runner)
            && k.job == job
            && done
                .map(|d| (d - k.at).num_minutes().abs() < 30)
                .unwrap_or(true)
    })
}
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Rerun {
    pub repo: String,
    pub run_id: u64,
    pub attempt: u64,
    pub at: DateTime<Utc>,
    pub jobs: Vec<String>,
    pub reason: String,
    pub how: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Ledger {
    pub killed: Vec<Killed>,
    pub reruns: Vec<Rerun>,
    /// (run_id, attempt) already evaluated
    pub evaluated: Vec<(u64, u64)>,
    /// job ids already turned into job-history verdicts
    pub judged_jobs: Vec<u64>,
}
pub struct LedgerFile {
    path: PathBuf,
    pub l: Mutex<Ledger>,
}
impl LedgerFile {
    pub fn open(path: PathBuf) -> Self {
        let l = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self {
            path,
            l: Mutex::new(l),
        }
    }
    pub fn save(&self) {
        let l = self.l.lock();
        let tmp = self.path.with_extension("tmp");
        if std::fs::write(&tmp, serde_json::to_vec_pretty(&*l).unwrap()).is_ok() {
            let _ = std::fs::rename(&tmp, &self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(slot: &str, finished: bool) -> JobRecord {
        JobRecord {
            slot: slot.into(),
            repo: "LoopyLuci/TransferDaemon".into(),
            name: "job".into(),
            started: Utc::now(),
            finished: finished.then_some(Utc::now()),
            result: "Succeeded".into(),
            duration_s: None,
            run_id: None,
            job_id: None,
            verdict: None,
            rerun: false,
        }
    }

    #[test]
    fn counts_only_finished_jobs_per_slot() {
        let recs = vec![
            rec("ar-shivati-td-linux-1", true),
            rec("ar-shivati-td-linux-1", true),
            rec("ar-shivati-td-linux-1", false),
            rec("ar-shivati-td-win-1", true),
        ];
        let m = count_finished_by_slot(&recs);
        assert_eq!(m.get("ar-shivati-td-linux-1"), Some(&2));
        assert_eq!(m.get("ar-shivati-td-win-1"), Some(&1));
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn empty_ledger_counts_nothing() {
        assert!(count_finished_by_slot(&[]).is_empty());
    }

    #[test]
    fn supervisor_kill_matches_runner_job_and_time() {
        let at = Utc::now();
        let k = vec![Killed {
            runner: "r1".into(),
            job: "build".into(),
            at,
            why: "sleep".into(),
        }];
        let soon = Some(at + chrono::Duration::minutes(5));
        let late = Some(at + chrono::Duration::minutes(90));
        assert!(killed_by_us(&k, "r1", "build", soon));
        assert!(killed_by_us(&k, "r1", "build", None));
        assert!(!killed_by_us(&k, "r1", "build", late));
        assert!(!killed_by_us(&k, "r2", "build", soon));
        assert!(!killed_by_us(&k, "r1", "test", soon));
    }
    #[test]
    fn supervisor_kill_matches_a_fresh_registration_name() {
        let at = Utc::now();
        let k = vec![Killed {
            runner: "r1".into(),
            job: "build".into(),
            at,
            why: "sleep".into(),
        }];
        assert!(killed_by_us(&k, "r1.r2", "build", Some(at)));
        assert!(!killed_by_us(&k, "r2.r2", "build", Some(at)));
    }
}
