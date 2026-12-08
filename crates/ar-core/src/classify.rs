//! Decides whether a failed job failed because of the runner/infrastructure (safe to re-run automatically)
//! or because of the code (a real test/build failure, which is never re-run).
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "kind", content = "reason", rename_all = "snake_case")]
pub enum Verdict {
    /// Runner lost, killed, mis-configured, out of disk/memory: re-run.
    Infra(String),
    /// A step in the workflow itself failed: never re-run.
    Real(String),
    /// Somebody cancelled the run: leave it alone.
    Cancelled,
    Success,
}
impl Verdict {
    pub fn is_infra(&self) -> bool {
        matches!(self, Verdict::Infra(_))
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct StepInfo {
    pub name: String,
    pub conclusion: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct JobFacts {
    pub conclusion: Option<String>,
    pub steps: Vec<StepInfo>,
    /// Check-run annotations (where GitHub reports "lost communication" and shutdown signals).
    pub annotations: Vec<String>,
    /// The job log (may be empty when GitHub has no log, e.g. runner lost before upload).
    pub log: String,
    /// AutoRunners itself stopped this job (sleep, pause, shutdown) while it was running.
    pub killed_by_supervisor: bool,
    /// The forge's own verdict when it records one (DevPlat's finish `reason`): "infra" or "real".
    pub forge_reason: Option<String>,
}

/// (pattern, reason). Lower-cased substring match against annotations + the log text of failed steps only.
pub const INFRA_PATTERNS: &[(&str, &str)] = &[
    (
        "autorunners-simulated-infra-failure",
        "simulated infrastructure failure (AutoRunners self-test)",
    ),
    (
        "lost communication with the server",
        "runner lost communication with GitHub",
    ),
    (
        "the runner has received a shutdown signal",
        "runner was shut down mid-job",
    ),
    (
        "the operation was canceled because the runner",
        "runner went away",
    ),
    ("runner connect error", "runner could not connect"),
    (
        "could not execute process `sccache",
        "compiler cache wrapper not runnable",
    ),
    (
        "could not execute process `\"sccache",
        "compiler cache wrapper not runnable",
    ),
    ("sccache: error: failed to", "compiler cache server error"),
    (
        "couldn't determine current working directory",
        "runner work directory vanished",
    ),
    (
        "/bin/bash: c:",
        "Windows job ran the wrong bash (WSL bash instead of Git Bash)",
    ),
    ("no space left on device", "disk full"),
    (
        "could not get lock /var/lib/apt",
        "apt lock held by another runner slot",
    ),
    (
        "could not get lock /var/lib/dpkg",
        "dpkg lock held by another runner slot",
    ),
    ("there is not enough space on the disk", "disk full"),
    (
        "(signal: 9, sigkill: kill)",
        "process killed (out of memory)",
    ),
    (
        "killed signal terminated program",
        "compiler killed (out of memory)",
    ),
    (
        "failed to download action",
        "could not download an action (network)",
    ),
    (
        "unable to resolve action",
        "could not resolve an action (network)",
    ),
    ("could not resolve host: github.com", "network down"),
    (
        "error: could not create temp dir",
        "temp directory not writable",
    ),
    (
        "access to the path",
        "file locked or not writable on the runner",
    ),
];

/// The part of a GitHub job log that belongs to failed steps. A log is split into sections at `##[group]`
/// lines (one per step); a failed step is the one that carries a `##[error]` line. Text of steps that passed
/// (for example a harmless "access to the path" warning) must never make a real failure look like infra.
/// A log without any `##[group]` marker cannot be segmented and is used whole (self-test logs, other forges).
pub fn failed_step_log(log: &str) -> String {
    if !log.contains("##[group]") {
        return log.to_string();
    }
    let mut sections: Vec<Vec<&str>> = vec![vec![]];
    for line in log.lines() {
        if line.contains("##[group]") {
            sections.push(vec![]);
        }
        sections.last_mut().unwrap().push(line);
    }
    sections
        .iter()
        .filter(|s| s.iter().any(|l| l.contains("##[error]")))
        .map(|s| s.join("\n"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// What to re-run for a run whose failed jobs include `infra_jobs` infrastructure failures out of `failed_total`.
#[derive(Debug, PartialEq, Eq)]
pub enum RerunPlan {
    Nothing,
    /// Every failed job is infra: "re-run failed jobs" for the whole run.
    WholeRun,
    /// Mixed with real failures: only these jobs (all of them), never the real failures.
    Jobs(Vec<u64>),
}
pub fn rerun_plan(infra_jobs: &[u64], failed_total: usize) -> RerunPlan {
    if infra_jobs.is_empty() {
        RerunPlan::Nothing
    } else if infra_jobs.len() == failed_total {
        RerunPlan::WholeRun
    } else {
        RerunPlan::Jobs(infra_jobs.to_vec())
    }
}

pub fn classify(f: &JobFacts) -> Verdict {
    match f.conclusion.as_deref() {
        Some("success") | Some("skipped") | Some("neutral") => return Verdict::Success,
        _ => {}
    }
    if f.killed_by_supervisor {
        return Verdict::Infra(
            "stopped by AutoRunners while running (sleep, pause or shutdown)".into(),
        );
    }
    match f.forge_reason.as_deref() {
        Some("infra") => {
            return Verdict::Infra(
                f.annotations
                    .first()
                    .filter(|m| !m.is_empty())
                    .cloned()
                    .unwrap_or_else(|| "the runner reported an infrastructure failure".into()),
            )
        }
        Some("real") => return Verdict::Real("the job failed".into()),
        _ => {}
    }
    let hay = format!("{}\n{}", f.annotations.join("\n"), failed_step_log(&f.log)).to_lowercase();
    for (p, why) in INFRA_PATTERNS {
        if hay.contains(p) {
            return Verdict::Infra((*why).into());
        }
    }
    let failed: Vec<&StepInfo> = f
        .steps
        .iter()
        .filter(|s| s.conclusion.as_deref() == Some("failure"))
        .collect();
    if f.conclusion.as_deref() == Some("cancelled") {
        return if failed.is_empty() {
            Verdict::Cancelled
        } else {
            Verdict::Real(format!("step '{}' failed", failed[0].name))
        };
    }
    // A job that never got past "Set up job" failed in the runner, not in the code.
    let ran_user_step = f.steps.iter().any(|s| {
        s.name != "Set up job"
            && s.conclusion.is_some()
            && s.conclusion.as_deref() != Some("skipped")
    });
    if f.steps.is_empty()
        || (!ran_user_step
            && f.steps
                .iter()
                .any(|s| s.name == "Set up job" && s.conclusion.as_deref() == Some("failure")))
    {
        return Verdict::Infra("job failed before any workflow step ran (runner setup)".into());
    }
    match failed.first() {
        Some(s) => Verdict::Real(format!("step '{}' failed", s.name)),
        None => Verdict::Real("job failed".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn step(n: &str, c: &str) -> StepInfo {
        StepInfo {
            name: n.into(),
            conclusion: Some(c.into()),
        }
    }
    fn job(c: &str, log: &str, steps: Vec<StepInfo>) -> JobFacts {
        JobFacts {
            conclusion: Some(c.into()),
            steps,
            log: log.into(),
            ..Default::default()
        }
    }

    #[test]
    fn apt_lock_race_is_infra() {
        let j = job(
            "failure",
            "E: Could not get lock /var/lib/apt/lists/lock. It is held by process 3089 (apt-get)",
            vec![
                step("Set up job", "success"),
                step("Run sudo apt-get update", "failure"),
            ],
        );
        assert!(classify(&j).is_infra());
    }
    #[test]
    fn tonight_sccache_failure_is_infra() {
        let j = job("failure", "error: could not execute process `sccache /home/gh-runner/.rustup/.../rustc -vV` (never executed)", vec![step("Set up job","success"), step("Run cargo check","failure")]);
        assert!(classify(&j).is_infra());
    }
    #[test]
    fn tonight_wrong_bash_is_infra() {
        let j = job(
            "failure",
            "/bin/bash: C:ciwinrunner-1_work_temp6f1.sh: No such file or directory",
            vec![
                step("Set up job", "success"),
                step("Run actions-rust-lang/setup-rust-toolchain@v1", "failure"),
            ],
        );
        assert_eq!(
            classify(&j),
            Verdict::Infra("Windows job ran the wrong bash (WSL bash instead of Git Bash)".into())
        );
    }
    #[test]
    fn cwd_vanished_is_infra() {
        assert!(classify(&job(
            "failure",
            "sccache: Couldn't determine current working directory",
            vec![step("x", "failure")]
        ))
        .is_infra());
    }
    #[test]
    fn runner_lost_annotation_is_infra() {
        let mut j = job("failure", "", vec![]);
        j.annotations = vec![
            "The self-hosted runner: ar-shivati-td-linux-1 lost communication with the server."
                .into(),
        ];
        assert!(classify(&j).is_infra());
    }
    #[test]
    fn killed_by_us_is_infra_even_if_cancelled() {
        let mut j = job("cancelled", "", vec![step("Run tests", "cancelled")]);
        j.killed_by_supervisor = true;
        assert!(classify(&j).is_infra());
    }
    #[test]
    fn real_test_failure_is_not_retried() {
        let j = job("failure", "test result: FAILED. 41 passed; 1 failed\nerror: test failed, to rerun pass `-p transferd-core --lib`", vec![step("Set up job","success"), step("Run cargo test --workspace","failure")]);
        assert_eq!(
            classify(&j),
            Verdict::Real("step 'Run cargo test --workspace' failed".into())
        );
    }
    #[test]
    fn compile_error_is_not_retried() {
        let j = job(
            "failure",
            "error[E0308]: mismatched types",
            vec![
                step("Set up job", "success"),
                step("Run cargo build", "failure"),
            ],
        );
        assert!(!classify(&j).is_infra());
    }
    #[test]
    fn user_cancel_left_alone() {
        assert_eq!(
            classify(&job("cancelled", "", vec![step("Set up job", "success")])),
            Verdict::Cancelled
        );
    }
    #[test]
    fn setup_failure_is_infra() {
        assert!(classify(&job("failure", "", vec![step("Set up job", "failure")])).is_infra());
    }
    #[test]
    fn no_steps_is_infra() {
        assert!(classify(&job("failure", "", vec![])).is_infra());
    }
    #[test]
    fn success() {
        assert_eq!(classify(&job("success", "", vec![])), Verdict::Success);
    }
    #[test]
    fn oom_is_infra() {
        assert!(classify(&job("failure", "error: could not compile `gtk` (lib)\nCaused by: process didn't exit successfully: (signal: 9, SIGKILL: kill)", vec![step("Run cargo test","failure")])).is_infra());
    }

    const PASSING_STEP_NOISE: &str = "2026-01-01T00:00:00Z ##[group]Run actions/checkout@v4
        2026-01-01T00:00:01Z warning: access to the path 'index.lock' is denied, retrying
        2026-01-01T00:00:02Z ##[endgroup]
        2026-01-01T00:00:03Z ##[group]Run cargo test
        2026-01-01T00:00:04Z test result: FAILED. 41 passed; 1 failed
        2026-01-01T00:00:05Z ##[error]Process completed with exit code 101.
";

    #[test]
    fn pattern_in_passing_step_with_real_failure_is_real() {
        let j = job(
            "failure",
            PASSING_STEP_NOISE,
            vec![
                step("Set up job", "success"),
                step("Run cargo test", "failure"),
            ],
        );
        assert_eq!(
            classify(&j),
            Verdict::Real("step 'Run cargo test' failed".into())
        );
    }
    #[test]
    fn pattern_in_failed_step_is_infra() {
        let log = "##[group]Run build
step ok
##[endgroup]
##[group]Run cargo test
error: No space left on device
##[error]Process completed with exit code 1.
";
        let j = job(
            "failure",
            log,
            vec![
                step("Set up job", "success"),
                step("Run cargo test", "failure"),
            ],
        );
        assert!(classify(&j).is_infra());
    }
    #[test]
    fn failed_step_log_skips_passing_sections() {
        let t = failed_step_log(PASSING_STEP_NOISE);
        assert!(t.contains("FAILED"));
        assert!(!t.to_lowercase().contains("access to the path"));
    }
    #[test]
    fn unsegmented_log_is_used_whole() {
        assert_eq!(failed_step_log("plain text"), "plain text");
    }

    #[test]
    fn rerun_plan_covers_all_infra_jobs_in_a_mixed_run() {
        assert_eq!(rerun_plan(&[], 2), RerunPlan::Nothing);
        assert_eq!(rerun_plan(&[1, 2], 2), RerunPlan::WholeRun);
        assert_eq!(rerun_plan(&[1, 2], 3), RerunPlan::Jobs(vec![1, 2]));
    }

    #[test]
    fn forge_reason_decides_for_forges_that_record_one() {
        let mut j = job("failure", "", vec![step("job", "failure")]);
        j.forge_reason = Some("real".into());
        assert!(matches!(classify(&j), Verdict::Real(_)));
        j.forge_reason = Some("infra".into());
        j.annotations = vec!["disk full".into()];
        assert_eq!(classify(&j), Verdict::Infra("disk full".into()));
        // a real reason never turns into infra by pattern
        j.forge_reason = Some("real".into());
        j.annotations = vec!["no space left on device".into()];
        assert!(matches!(classify(&j), Verdict::Real(_)));
    }
}
