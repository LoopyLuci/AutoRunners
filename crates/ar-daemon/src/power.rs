//! Sleep/wake: Windows suspend/resume notifications, a clock-jump watchdog (in case a notification is missed),
//! and the Task Scheduler wake task (Power-Troubleshooter event 1) calling POST /api/v1/power/resume.
use crate::daemon::D;
use std::time::Duration;

pub fn start(d: D) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<u32>();
    #[cfg(windows)]
    {
        let tx2 = tx.clone();
        match crate::win::register_power(Box::new(move |k| {
            let _ = tx2.send(k);
        })) {
            Ok(_) => d.ev(
                "power",
                "info",
                None,
                "listening for Windows suspend/resume notifications",
            ),
            Err(e) => d.ev(
                "power",
                "error",
                None,
                format!("could not register for power notifications: {e}"),
            ),
        }
    }
    let _ = tx;
    let d2 = d.clone();
    tokio::spawn(async move {
        while let Some(k) = rx.recv().await {
            #[cfg(windows)]
            match k {
                crate::win::PBT_APMSUSPEND => d2.on_suspend("Windows PBT_APMSUSPEND").await,
                crate::win::PBT_APMRESUMEAUTOMATIC | crate::win::PBT_APMRESUMESUSPEND => {
                    let d3 = d2.clone();
                    tokio::spawn(async move { d3.on_resume("Windows PBT_APMRESUME").await });
                }
                _ => {}
            }
            #[cfg(not(windows))]
            let _ = k;
        }
    });
    // Watchdog: if the wall clock jumps far past our 5 s tick, the PC slept (or the process was frozen).
    tokio::spawn(async move {
        let mut last = chrono::Utc::now();
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let now = chrono::Utc::now();
            let gap = (now - last).num_seconds();
            last = now;
            if gap > 90 {
                let d3 = d.clone();
                tokio::spawn(async move {
                    d3.on_resume(&format!("clock jumped {gap}s (missed wake notification)"))
                        .await
                });
            }
        }
    });
}
