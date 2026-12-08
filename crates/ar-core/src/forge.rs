//! What AutoRunners needs from a code forge. GitHub (through the `gh` CLI) and DevPlat implement it in the
//! daemon; everything that scans runs, classifies failures and re-runs jobs talks to this trait only.
//!
//! Runs and jobs are exchanged in the GitHub Actions JSON shape (`id`, `name`, `status`, `conclusion`,
//! `run_attempt`, `updated_at`, `completed_at`, `runner_name`, `steps`), so one scan works for every forge.
use crate::classify::JobFacts;
use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value;

/// The error text a forge returns for an operation it lacks.
pub fn unsupported(what: &str) -> anyhow::Error {
    anyhow::anyhow!("{what}: not supported by this DevPlat version")
}

#[async_trait]
pub trait Forge: Send + Sync {
    fn kind(&self) -> crate::config::ForgeKind;
    /// Token a runner registers with. DevPlat runners use the pool credential file instead.
    async fn registration_token(&self, repo: &str) -> Result<String>;
    /// Remove a runner registration (a no-op for forges whose runners are not registered).
    async fn unregister(&self, repo: &str, runner_id: u64) -> Result<()>;
    async fn list_runs(&self, repo: &str, limit: u32) -> Result<Vec<Value>>;
    async fn list_jobs(&self, repo: &str, run: u64) -> Result<Vec<Value>>;
    /// The job's log; empty when the forge has none.
    async fn job_log(&self, repo: &str, job: u64) -> String;
    /// Annotations: messages the forge attached to a job (GitHub check-run annotations).
    async fn annotations(&self, repo: &str, job: u64) -> Vec<String>;
    /// Whether this forge lets AutoRunners re-run jobs. DevPlat requeues infrastructure failures itself.
    fn can_rerun(&self) -> bool;
    async fn rerun_failed(&self, repo: &str, run: u64) -> Result<()>;
    async fn rerun_job(&self, repo: &str, job: u64) -> Result<()>;
    /// Everything the classifier needs about one failed job (a job object from [`Forge::list_jobs`]).
    async fn job_facts(&self, repo: &str, job: &Value, killed_by_supervisor: bool) -> JobFacts;
}
