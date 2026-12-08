//! GitHub access through the `gh` CLI (uses the user's existing keyring login; AutoRunners stores no GitHub token).
use anyhow::{anyhow, Context, Result};
use ar_core::classify::{JobFacts, StepInfo};
use ar_core::config::ForgeKind;
use ar_core::forge::Forge;
use async_trait::async_trait;
use serde_json::Value;
use std::time::Duration;

#[derive(Clone)]
pub struct Gh {
    pub bin: String,
}

pub fn hidden(cmd: &mut tokio::process::Command) -> &mut tokio::process::Command {
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000);
    } // CREATE_NO_WINDOW
    cmd
}

/// Fetch pages 1..=max_pages until one comes back shorter than `per_page`.
pub async fn collect_pages<F, Fut>(
    per_page: u32,
    max_pages: u32,
    mut fetch: F,
) -> Result<Vec<Value>>
where
    F: FnMut(u32) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<Value>>>,
{
    let mut out = vec![];
    for page in 1..=max_pages {
        let items = fetch(page).await?;
        let n = items.len() as u32;
        out.extend(items);
        if n < per_page {
            break;
        }
    }
    Ok(out)
}

impl Gh {
    pub fn new(bin: &str) -> Self {
        Self {
            bin: bin.to_string(),
        }
    }
    pub async fn raw(&self, args: &[String], timeout: u64) -> Result<String> {
        let mut c = tokio::process::Command::new(&self.bin);
        c.args(args)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        hidden(&mut c);
        let out = tokio::time::timeout(Duration::from_secs(timeout), c.output())
            .await
            .map_err(|_| anyhow!("gh {} timed out", args.join(" ")))??;
        if !out.status.success() {
            let e = String::from_utf8_lossy(&out.stderr);
            return Err(anyhow!(
                "gh {} failed: {}",
                args.first().cloned().unwrap_or_default(),
                e.trim()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    }
    pub async fn api(&self, method: &str, path: &str) -> Result<Value> {
        let s = self
            .raw(&["api".into(), "-X".into(), method.into(), path.into()], 60)
            .await?;
        if s.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&s).with_context(|| format!("bad JSON from {path}"))
    }
    pub async fn registration_token(&self, repo: &str) -> Result<String> {
        let v = self
            .api(
                "POST",
                &format!("repos/{repo}/actions/runners/registration-token"),
            )
            .await?;
        v["token"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| anyhow!("no registration token in response"))
    }
    /// GET a list endpoint page by page (`per_page=100`) and collect `key` from every page, up to `max_pages`.
    pub async fn paged(
        &self,
        path: &str,
        key: &str,
        per_page: u32,
        max_pages: u32,
    ) -> Result<Vec<Value>> {
        let sep = if path.contains('?') { '&' } else { '?' };
        collect_pages(per_page, max_pages, |page| async move {
            let v = self
                .api(
                    "GET",
                    &format!("{path}{sep}per_page={per_page}&page={page}"),
                )
                .await?;
            Ok(v[key].as_array().cloned().unwrap_or_default())
        })
        .await
    }
    pub async fn runners(&self, repo: &str) -> Result<Vec<Value>> {
        self.paged(&format!("repos/{repo}/actions/runners"), "runners", 100, 10)
            .await
    }
    pub async fn delete_runner(&self, repo: &str, id: u64) -> Result<()> {
        self.api("DELETE", &format!("repos/{repo}/actions/runners/{id}"))
            .await
            .map(|_| ())
    }
    pub async fn recent_runs(&self, repo: &str, per_page: u32) -> Result<Vec<Value>> {
        // Pages of up to 100 until `per_page` runs are collected.
        let page_size = per_page.clamp(1, 100);
        let pages = per_page.div_ceil(page_size).max(1);
        let mut runs = self
            .paged(
                &format!("repos/{repo}/actions/runs"),
                "workflow_runs",
                page_size,
                pages,
            )
            .await?;
        runs.truncate(per_page as usize);
        Ok(runs)
    }
    pub async fn jobs(&self, repo: &str, run: u64) -> Result<Vec<Value>> {
        self.paged(
            &format!("repos/{repo}/actions/runs/{run}/jobs"),
            "jobs",
            100,
            10,
        )
        .await
    }
    pub async fn job_log(&self, repo: &str, job: u64) -> String {
        self.raw(
            &[
                "api".into(),
                format!("repos/{repo}/actions/jobs/{job}/logs"),
            ],
            90,
        )
        .await
        .unwrap_or_default()
    }
    pub async fn annotations(&self, repo: &str, job: u64) -> Vec<String> {
        match self
            .api("GET", &format!("repos/{repo}/check-runs/{job}/annotations"))
            .await
        {
            Ok(Value::Array(a)) => a
                .iter()
                .filter_map(|x| x["message"].as_str().map(String::from))
                .collect(),
            _ => vec![],
        }
    }
    pub async fn rerun_failed(&self, repo: &str, run: u64) -> Result<()> {
        self.api(
            "POST",
            &format!("repos/{repo}/actions/runs/{run}/rerun-failed-jobs"),
        )
        .await
        .map(|_| ())
    }
    pub async fn rerun_job(&self, repo: &str, job: u64) -> Result<()> {
        self.api("POST", &format!("repos/{repo}/actions/jobs/{job}/rerun"))
            .await
            .map(|_| ())
    }
    pub async fn latest_release(&self, repo: &str) -> Result<String> {
        let v = self
            .api("GET", &format!("repos/{repo}/releases/latest"))
            .await?;
        Ok(v["tag_name"]
            .as_str()
            .unwrap_or("")
            .trim_start_matches('v')
            .to_string())
    }
    pub async fn ok(&self) -> bool {
        self.api("GET", "rate_limit").await.is_ok()
    }
}

/// GitHub behind the [`Forge`] trait: every call goes through the existing `gh` wrappers above.
pub struct GithubForge(pub Gh);

#[async_trait]
impl Forge for GithubForge {
    fn kind(&self) -> ForgeKind {
        ForgeKind::Github
    }
    async fn registration_token(&self, repo: &str) -> Result<String> {
        self.0.registration_token(repo).await
    }
    async fn unregister(&self, repo: &str, runner_id: u64) -> Result<()> {
        self.0.delete_runner(repo, runner_id).await
    }
    async fn list_runs(&self, repo: &str, limit: u32) -> Result<Vec<Value>> {
        self.0.recent_runs(repo, limit).await
    }
    async fn list_jobs(&self, repo: &str, run: u64) -> Result<Vec<Value>> {
        self.0.jobs(repo, run).await
    }
    async fn job_log(&self, repo: &str, job: u64) -> String {
        self.0.job_log(repo, job).await
    }
    async fn annotations(&self, repo: &str, job: u64) -> Vec<String> {
        self.0.annotations(repo, job).await
    }
    fn can_rerun(&self) -> bool {
        true
    }
    async fn rerun_failed(&self, repo: &str, run: u64) -> Result<()> {
        self.0.rerun_failed(repo, run).await
    }
    async fn rerun_job(&self, repo: &str, job: u64) -> Result<()> {
        self.0.rerun_job(repo, job).await
    }
    async fn job_facts(&self, repo: &str, job: &Value, killed_by_supervisor: bool) -> JobFacts {
        let jid = job["id"].as_u64().unwrap_or(0);
        let mut f = JobFacts {
            conclusion: job["conclusion"].as_str().map(String::from),
            killed_by_supervisor,
            ..Default::default()
        };
        f.steps = job["steps"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|s| StepInfo {
                        name: s["name"].as_str().unwrap_or("").into(),
                        conclusion: s["conclusion"].as_str().map(String::from),
                    })
                    .collect()
            })
            .unwrap_or_default();
        f.annotations = self.0.annotations(repo, jid).await;
        if !killed_by_supervisor {
            f.log = self.0.job_log(repo, jid).await;
        }
        f
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn collects_every_page_until_a_short_one() {
        let r = collect_pages(2, 10, |p| async move {
            Ok(match p {
                1 => vec![json!(1), json!(2)],
                2 => vec![json!(3), json!(4)],
                _ => vec![json!(5)],
            })
        })
        .await
        .unwrap();
        assert_eq!(r.len(), 5);
    }
    #[tokio::test]
    async fn stops_at_max_pages() {
        let r = collect_pages(1, 3, |_| async { Ok(vec![json!(0)]) })
            .await
            .unwrap();
        assert_eq!(r.len(), 3);
    }
}
