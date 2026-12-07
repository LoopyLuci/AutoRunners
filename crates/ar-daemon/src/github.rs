//! GitHub access through the `gh` CLI (uses the user's existing keyring login; AutoRunners stores no GitHub token).
use anyhow::{anyhow, Context, Result};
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
    pub async fn runners(&self, repo: &str) -> Result<Vec<Value>> {
        let v = self
            .api("GET", &format!("repos/{repo}/actions/runners?per_page=100"))
            .await?;
        Ok(v["runners"].as_array().cloned().unwrap_or_default())
    }
    pub async fn delete_runner(&self, repo: &str, id: u64) -> Result<()> {
        self.api("DELETE", &format!("repos/{repo}/actions/runners/{id}"))
            .await
            .map(|_| ())
    }
    pub async fn recent_runs(&self, repo: &str, per_page: u32) -> Result<Vec<Value>> {
        let v = self
            .api(
                "GET",
                &format!("repos/{repo}/actions/runs?per_page={per_page}"),
            )
            .await?;
        Ok(v["workflow_runs"].as_array().cloned().unwrap_or_default())
    }
    pub async fn run(&self, repo: &str, id: u64) -> Result<Value> {
        self.api("GET", &format!("repos/{repo}/actions/runs/{id}"))
            .await
    }
    pub async fn jobs(&self, repo: &str, run: u64) -> Result<Vec<Value>> {
        let v = self
            .api(
                "GET",
                &format!("repos/{repo}/actions/runs/{run}/jobs?per_page=100"),
            )
            .await?;
        Ok(v["jobs"].as_array().cloned().unwrap_or_default())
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
