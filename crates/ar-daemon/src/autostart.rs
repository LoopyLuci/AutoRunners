//! Windows Task Scheduler integration (no admin rights needed):
//!  - "AutoRunners Service": at logon + every 5 minutes (watchdog; a second copy exits at once), restarts on failure.
//!  - "AutoRunners Wake": on System event Microsoft-Windows-Power-Troubleshooter id 1 (the PC woke up), runs the wake handler.
use crate::daemon::D;
use anyhow::{bail, Result};
use serde_json::{json, Value};

/// DOMAIN\\user of the account AutoRunners runs as. A logon trigger without a UserId means "any user" and needs admin.
fn user_id() -> String {
    std::env::var("USERDOMAIN")
        .map(|d| format!("{d}\\{}", std::env::var("USERNAME").unwrap_or_default()))
        .unwrap_or_default()
}

fn xml(desc: &str, triggers: &str, exe: &str, args: &str) -> String {
    let user = user_id();
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.4" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>{desc}</Description><Author>AutoRunners</Author></RegistrationInfo>
  <Triggers>{triggers}</Triggers>
  <Principals><Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings><StopOnIdleEnd>false</StopOnIdleEnd><RestartOnIdle>false</RestartOnIdle></IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
    <RestartOnFailure><Interval>PT1M</Interval><Count>999</Count></RestartOnFailure>
  </Settings>
  <Actions Context="Author"><Exec><Command>"{exe}"</Command><Arguments>{args}</Arguments></Exec></Actions>
</Task>"#
    )
}

pub const SERVICE_TASK: &str = "AutoRunners Service";
pub const WAKE_TASK: &str = "AutoRunners Wake";

fn create(name: &str, body: &str, dir: &std::path::Path) -> Result<()> {
    let f = dir.join(format!("{}.xml", name.replace(' ', "-")));
    let mut bytes = vec![0xFF, 0xFE];
    for u in body.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    std::fs::write(&f, bytes)?;
    let o = std::process::Command::new("schtasks")
        .args([
            "/Create",
            "/F",
            "/TN",
            name,
            "/XML",
            &f.display().to_string(),
        ])
        .output()?;
    if !o.status.success() {
        bail!(
            "schtasks {name}: {}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
    }
    Ok(())
}
fn query(name: &str) -> Value {
    match std::process::Command::new("schtasks")
        .args(["/Query", "/TN", name, "/FO", "LIST"])
        .output()
    {
        Ok(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout);
            let st = s
                .lines()
                .find(|l| l.starts_with("Status:"))
                .map(|l| l[7..].trim().to_string())
                .unwrap_or_default();
            json!({"name": name, "installed": true, "status": st})
        }
        _ => json!({"name": name, "installed": false}),
    }
}

pub async fn run(d: &D, install: bool) -> Result<Value> {
    if install {
        let exe = std::env::current_exe()?;
        let dir = exe.parent().unwrap();
        let _ = dir;
        let start = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string();
        let svc = xml("Starts the AutoRunners supervisor at logon and keeps it running (a second copy exits immediately).",
            &format!("<LogonTrigger><Enabled>true</Enabled><UserId>{}</UserId></LogonTrigger><TimeTrigger><Repetition><Interval>PT5M</Interval><StopAtDurationEnd>false</StopAtDurationEnd></Repetition><StartBoundary>{start}</StartBoundary><Enabled>true</Enabled></TimeTrigger>", user_id()),
            &exe.display().to_string(), "");
        let q = "&lt;QueryList&gt;&lt;Query Id=\"0\" Path=\"System\"&gt;&lt;Select Path=\"System\"&gt;*[System[Provider[@Name='Microsoft-Windows-Power-Troubleshooter'] and EventID=1]]&lt;/Select&gt;&lt;/Query&gt;&lt;/QueryList&gt;";
        let wake = xml("Tells AutoRunners the PC woke up (Power-Troubleshooter event 1) so runners restart, re-check and pick up queued jobs.",
            &format!("<EventTrigger><Enabled>true</Enabled><Subscription>{q}</Subscription><Delay>PT10S</Delay></EventTrigger>"),
            &exe.display().to_string(), "--wake");
        create(SERVICE_TASK, &svc, &d.data)?;
        create(WAKE_TASK, &wake, &d.data)?;
        d.ev(
            "lifecycle",
            "info",
            None,
            "autostart tasks installed (logon + watchdog, wake handler)",
        );
    }
    Ok(json!({"tasks": [query(SERVICE_TASK), query(WAKE_TASK)]}))
}
