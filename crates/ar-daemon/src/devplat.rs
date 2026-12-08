//! DevPlat behind the [`Forge`] trait. Runs and jobs come from DevPlat's REST API with the runner pool's
//! credential (read from the configured file on every call, never logged or put in an error message).
//!
//! DevPlat's own runner (`devplat runner --claim`) takes jobs and finishes them; AutoRunners only supervises it,
//! so this client is read-only: it lists the pool's jobs and how they ended. DevPlat requeues infrastructure
//! failures itself (`ci_infra_retries`), so AutoRunners never re-runs a DevPlat job.
use anyhow::{anyhow, bail, Context, Result};
use ar_core::classify::{JobFacts, StepInfo};
use ar_core::config::ForgeKind;
use ar_core::forge::{unsupported, Forge};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

/// How far back the pool's job list reaches.
const LOOKBACK_SECS: i64 = 48 * 3600;

pub struct DevplatForge {
    pub url: String,
    pub pool: String,
    pub credential_file: PathBuf,
    http: reqwest::Client,
}

/// A job handed out by `POST /api/v1/runner/claim`.
#[allow(dead_code)] // exercised by the DevPlat integration test
#[derive(Debug, Clone, PartialEq)]
pub struct Claimed {
    pub job_id: i64,
    pub job_token: String,
    pub name: String,
    pub repository: String,
}

impl DevplatForge {
    pub fn new(url: &str, pool: &str, credential_file: &str) -> Self {
        Self {
            url: url.trim_end_matches('/').to_string(),
            pool: pool.to_string(),
            credential_file: PathBuf::from(credential_file),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(60))
                .build()
                .unwrap_or_default(),
        }
    }

    fn credential(&self) -> Result<String> {
        let c = std::fs::read_to_string(&self.credential_file).with_context(|| {
            format!(
                "reading the pool credential file {}",
                self.credential_file.display()
            )
        })?;
        let c = c.trim().to_string();
        if c.is_empty() {
            bail!(
                "the pool credential file {} is empty",
                self.credential_file.display()
            );
        }
        Ok(c)
    }

    async fn get(&self, path: &str) -> Result<Value> {
        let r = self
            .http
            .get(format!("{}{path}", self.url))
            .bearer_auth(self.credential()?)
            .send()
            .await
            .map_err(|e| anyhow!("DevPlat {path}: {}", e.without_url()))?;
        let status = r.status();
        let body: Value = r.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            bail!(
                "DevPlat {path} answered {status}: {}",
                body["error"]["message"].as_str().unwrap_or("")
            );
        }
        Ok(body)
    }

    #[allow(dead_code)] // exercised by the DevPlat integration test
    /// Ask for one job of this pool (what `devplat runner --claim` does). `None` when nothing is waiting.
    pub async fn claim(&self, labels: &[String], runner_name: &str) -> Result<Option<Claimed>> {
        let r = self
            .http
            .post(format!("{}/api/v1/runner/claim", self.url))
            .bearer_auth(self.credential()?)
            .json(&json!({"pool": self.pool, "labels": labels, "runner_name": runner_name}))
            .send()
            .await
            .map_err(|e| anyhow!("DevPlat claim: {}", e.without_url()))?;
        let status = r.status();
        if status == reqwest::StatusCode::NO_CONTENT {
            return Ok(None);
        }
        let body: Value = r.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            bail!(
                "DevPlat claim answered {status}: {}",
                body["error"]["message"].as_str().unwrap_or("")
            );
        }
        Ok(Some(Claimed {
            job_id: body["job_id"].as_i64().unwrap_or(0),
            job_token: body["token"]
                .as_str()
                .or_else(|| body["job_token"].as_str())
                .unwrap_or("")
                .to_string(),
            name: body["name"].as_str().unwrap_or("").to_string(),
            repository: body["repository"].as_str().unwrap_or("").to_string(),
        }))
    }

    /// The pool's recent jobs, in the GitHub Actions job shape (see [`Forge`]).
    pub async fn pool_jobs(&self, since: i64) -> Result<Vec<Value>> {
        let v = self
            .get(&format!("/api/v1/pools/{}/jobs?since={since}", self.pool))
            .await?;
        Ok(v.as_array()
            .map(|a| a.iter().map(map_job).collect())
            .unwrap_or_default())
    }
}

fn rfc3339(secs: Option<i64>) -> Value {
    secs.and_then(|s| DateTime::<Utc>::from_timestamp(s, 0))
        .map(|t| Value::String(t.to_rfc3339()))
        .unwrap_or(Value::Null)
}

/// DevPlat job -> GitHub-shaped job. `reason` and `message` are kept for [`Forge::job_facts`].
pub fn map_job(j: &Value) -> Value {
    let status = j["status"].as_str().unwrap_or("");
    let (st, conclusion) = match status {
        "success" => ("completed", Some("success")),
        "failed" => ("completed", Some("failure")),
        "cancelled" => ("completed", Some("cancelled")),
        "skipped" => ("completed", Some("skipped")),
        "queued" => ("queued", None),
        _ => ("in_progress", None),
    };
    json!({
        "id": j["id"],
        "name": j["name"],
        "run": j["run"],
        "status": st,
        "conclusion": conclusion,
        "runner_name": j["runner_name"],
        "started_at": rfc3339(j["started"].as_i64()),
        "completed_at": rfc3339(j["finished"].as_i64()),
        "retries": j["retries"],
        "reason": j["reason"],
        "message": j["message"],
        "created": j["created"],
        "steps": [],
    })
}

/// Group the pool's jobs into runs (a run is `completed` once none of its jobs is queued or running).
pub fn runs_from_jobs(jobs: &[Value]) -> Vec<Value> {
    let mut by: BTreeMap<i64, Vec<&Value>> = BTreeMap::new();
    for j in jobs {
        if let Some(r) = j["run"].as_i64() {
            by.entry(r).or_default().push(j);
        }
    }
    by.into_iter()
        .rev()
        .map(|(run, js)| {
            let done = js.iter().all(|j| j["status"] == "completed");
            let concl = |c: &str| js.iter().any(|j| j["conclusion"] == c);
            let conclusion = if !done {
                Value::Null
            } else if concl("failure") {
                json!("failure")
            } else if concl("cancelled") {
                json!("cancelled")
            } else {
                json!("success")
            };
            let attempt = js
                .iter()
                .filter_map(|j| j["retries"].as_i64())
                .max()
                .unwrap_or(0)
                + 1;
            let updated = js
                .iter()
                .filter_map(|j| {
                    j["completed_at"]
                        .as_str()
                        .or_else(|| j["started_at"].as_str())
                        .map(String::from)
                })
                .max()
                .or_else(|| {
                    js.iter()
                        .filter_map(|j| j["created"].as_i64())
                        .max()
                        .and_then(|c| rfc3339(Some(c)).as_str().map(String::from))
                })
                .unwrap_or_default();
            json!({
                "id": run,
                "status": if done { "completed" } else { "in_progress" },
                "conclusion": conclusion,
                "run_attempt": attempt,
                "updated_at": updated,
            })
        })
        .collect()
}

#[async_trait]
impl Forge for DevplatForge {
    fn kind(&self) -> ForgeKind {
        ForgeKind::Devplat
    }
    async fn registration_token(&self, _repo: &str) -> Result<String> {
        Err(unsupported(
            "registration tokens (DevPlat runners authenticate with the pool credential file)",
        ))
    }
    async fn unregister(&self, _repo: &str, _runner_id: u64) -> Result<()> {
        Ok(())
    }
    async fn list_runs(&self, _repo: &str, limit: u32) -> Result<Vec<Value>> {
        let since = Utc::now().timestamp() - LOOKBACK_SECS;
        let mut runs = runs_from_jobs(&self.pool_jobs(since).await?);
        runs.truncate(limit as usize);
        Ok(runs)
    }
    async fn list_jobs(&self, _repo: &str, run: u64) -> Result<Vec<Value>> {
        let since = Utc::now().timestamp() - LOOKBACK_SECS;
        Ok(self
            .pool_jobs(since)
            .await?
            .into_iter()
            .filter(|j| j["run"].as_u64() == Some(run))
            .collect())
    }
    async fn job_log(&self, _repo: &str, _job: u64) -> String {
        // The pool credential cannot read logs on this DevPlat version.
        String::new()
    }
    async fn annotations(&self, _repo: &str, _job: u64) -> Vec<String> {
        vec![]
    }
    fn can_rerun(&self) -> bool {
        false
    }
    async fn rerun_failed(&self, _repo: &str, _run: u64) -> Result<()> {
        Err(unsupported("re-running a run"))
    }
    async fn rerun_job(&self, _repo: &str, _job: u64) -> Result<()> {
        Err(unsupported("re-running a job"))
    }
    async fn job_facts(&self, _repo: &str, job: &Value, killed_by_supervisor: bool) -> JobFacts {
        JobFacts {
            conclusion: job["conclusion"].as_str().map(String::from),
            // DevPlat reports no step list: one failed pseudo-step so a failure is never read as "runner setup".
            steps: vec![StepInfo {
                name: "job".into(),
                conclusion: Some("failure".into()),
            }],
            annotations: job["message"]
                .as_str()
                .filter(|m| !m.is_empty())
                .map(|m| vec![m.to_string()])
                .unwrap_or_default(),
            log: String::new(),
            killed_by_supervisor,
            forge_reason: job["reason"]
                .as_str()
                .filter(|r| !r.is_empty())
                .map(String::from),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ar_core::classify::{classify, Verdict};

    fn pj(id: i64, run: i64, status: &str, reason: &str, retries: i64) -> Value {
        map_job(
            &json!({"id": id, "run": run, "name": "build", "status": status, "reason": reason,
            "finished": 1_800_000_000i64, "started": 1_799_999_000i64, "retries": retries,
            "runner_name": "ar-h-farm-1", "message": "", "created": 1_799_990_000i64}),
        )
    }

    #[test]
    fn maps_status_to_github_conclusions() {
        assert_eq!(pj(1, 1, "failed", "", 0)["conclusion"], "failure");
        assert_eq!(pj(1, 1, "success", "", 0)["conclusion"], "success");
        assert_eq!(pj(1, 1, "running", "", 0)["status"], "in_progress");
        assert_eq!(pj(1, 1, "queued", "", 0)["status"], "queued");
    }
    #[test]
    fn a_run_completes_only_when_every_job_is_done() {
        let runs = runs_from_jobs(&[pj(1, 7, "failed", "infra", 1), pj(2, 7, "running", "", 0)]);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["status"], "in_progress");
        let runs = runs_from_jobs(&[pj(1, 7, "failed", "infra", 1), pj(2, 7, "success", "", 0)]);
        assert_eq!(runs[0]["status"], "completed");
        assert_eq!(runs[0]["conclusion"], "failure");
        assert_eq!(runs[0]["run_attempt"], 2);
    }
    #[tokio::test]
    async fn verdicts_follow_the_finish_reason_and_never_rerun_real_failures() {
        let f = DevplatForge::new("http://127.0.0.1:1", "farm", "unused");
        let facts = f
            .job_facts("r", &pj(1, 1, "failed", "real", 0), false)
            .await;
        assert!(matches!(classify(&facts), Verdict::Real(_)));
        let facts = f
            .job_facts("r", &pj(1, 1, "failed", "infra", 0), false)
            .await;
        assert!(classify(&facts).is_infra());
        // no reason recorded and no infra text: a real failure, not "runner setup"
        let facts = f.job_facts("r", &pj(1, 1, "failed", "", 0), false).await;
        assert!(matches!(classify(&facts), Verdict::Real(_)));
        // stopped by AutoRunners: infra
        let facts = f.job_facts("r", &pj(1, 1, "failed", "", 0), true).await;
        assert!(classify(&facts).is_infra());
    }
    #[tokio::test]
    async fn unsupported_operations_say_so_and_never_leak_the_credential() {
        let f = DevplatForge::new("http://127.0.0.1:1", "farm", "unused");
        assert!(!f.can_rerun());
        let e = f.rerun_job("r", 1).await.unwrap_err().to_string();
        assert!(e.contains("not supported by this DevPlat version"), "{e}");
        let e = f.registration_token("r").await.unwrap_err().to_string();
        assert!(e.contains("not supported by this DevPlat version"), "{e}");
    }
    #[tokio::test]
    async fn missing_credential_file_is_a_clear_error() {
        let f = DevplatForge::new("http://127.0.0.1:1", "farm", "definitely-missing.cred");
        let e = f.pool_jobs(0).await.unwrap_err().to_string();
        assert!(e.contains("pool credential file"), "{e}");
    }

    /// End to end against a real DevPlat server, built from the DevPlat repo (branch feat/fabric-integration).
    /// Ignored by default; run with `AR_DEVPLAT_BIN=<path to devplat executable> cargo test -p ar-daemon -- --ignored devplat_server`.
    /// It makes a pool on a throw-away data folder, starts the server on loopback, checks the REST client
    /// against it (credential accepted, pool job list, claim answering "nothing waiting") and runs the exact
    /// `devplat runner --claim --once` command line a slot runs, which must end cleanly when no job waits.
    #[test]
    #[ignore = "needs AR_DEVPLAT_BIN: a devplat executable built from the DevPlat repo"]
    fn devplat_server_claim_roundtrip() {
        let Ok(bin) = std::env::var("AR_DEVPLAT_BIN") else {
            eprintln!("AR_DEVPLAT_BIN is not set; skipping");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let run = |args: &[&str]| {
            std::process::Command::new(&bin)
                .args(args)
                .output()
                .expect("run devplat")
        };
        let port = || {
            std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port()
        };
        let (p1, p2) = (port(), port());
        let made = run(&[
            "admin",
            "pool",
            "--data",
            data.to_str().unwrap(),
            "create",
            "farm",
            "--labels",
            "linux",
        ]);
        assert!(
            made.status.success(),
            "{}",
            String::from_utf8_lossy(&made.stderr)
        );
        let text = String::from_utf8_lossy(&made.stdout).to_string();
        let credential = text.lines().last().unwrap().trim().to_string();
        assert!(
            credential.starts_with("dpp_"),
            "no credential in the output"
        );
        let cred_file = dir.path().join("farm.cred");
        std::fs::write(&cred_file, &credential).unwrap();

        let mut server = std::process::Command::new(&bin)
            .args([
                "serve",
                "--data",
                data.to_str().unwrap(),
                "--listen",
                &format!("127.0.0.1:{p1}"),
                "--pages-listen",
                &format!("127.0.0.1:{p2}"),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("start devplat serve");
        let url = format!("http://127.0.0.1:{p1}");
        let rt = tokio::runtime::Runtime::new().unwrap();
        let forge = DevplatForge::new(&url, "farm", cred_file.to_str().unwrap());
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // wait for the server
            let mut jobs = None;
            for _ in 0..60 {
                if let Ok(j) = rt.block_on(forge.pool_jobs(0)) {
                    jobs = Some(j);
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            assert_eq!(jobs.expect("the server never answered").len(), 0);
            assert!(rt
                .block_on(forge.claim(&[], "ar-test-farm-1"))
                .unwrap()
                .is_none());
            // the slot's own command line
            let mut ctx =
                crate::backend::devplat_tests::ctx(ar_core::config::Platform::Windows, &["linux"]);
            let d = ctx.devplat.as_mut().unwrap();
            d.url = url.clone();
            d.credential_file = cred_file.display().to_string();
            let args = ctx.devplat_args().unwrap();
            let out = std::process::Command::new(&bin)
                .args(&args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }));
        let _ = server.kill();
        let _ = server.wait();
        if let Err(e) = outcome {
            std::panic::resume_unwind(e);
        }
    }
}
