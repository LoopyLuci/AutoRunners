//! autorunners: CLI for the AutoRunners service. Every operation in the registry is a subcommand.
use ar_core::client::Client;
use ar_core::ops::{ops, OpSpec};
use serde_json::{json, Value};

fn usage() {
    println!(
        "autorunners {} - control AutoRunners (self-hosted GitHub Actions runners)\n",
        ar_core::VERSION
    );
    println!("usage: autorunners <command> [--param value ...] [--yes] [--json]\n");
    println!("commands (dashes or underscores):");
    for o in ops() {
        println!(
            "  {:<18} {}{}",
            o.name.replace('_', "-"),
            o.summary,
            if o.destructive { "  [needs --yes]" } else { "" }
        );
    }
    println!(
        "  {:<18} same as simulate-resume (used by the Windows wake task)",
        "power resume"
    );
    println!("  {:<18} run an MCP server on stdio (for AI agents)", "mcp");
    println!(
        "  {:<18} run as an Agent Client Protocol agent on stdio (for editors such as Zed)",
        "acp"
    );
    println!("\nparameters: --pool td-linux --count 3 --full false --config @file.toml ...; values are JSON when they parse as JSON.");
}

fn parse_params(spec: &OpSpec, rest: &[String]) -> anyhow::Result<(Value, bool)> {
    let mut p = json!({});
    let mut raw = false;
    let mut i = 0;
    let props = spec
        .params
        .get("properties")
        .and_then(|x| x.as_object())
        .cloned()
        .unwrap_or_default();
    while i < rest.len() {
        let a = &rest[i];
        if a == "--json" {
            raw = true;
            i += 1;
            continue;
        }
        if a == "--yes" || a == "-y" {
            p["confirm"] = json!(true);
            i += 1;
            continue;
        }
        let Some(k) = a.strip_prefix("--") else {
            // a bare first value fills the first required param
            let req = spec.params["required"]
                .as_array()
                .and_then(|r| r.first())
                .and_then(|x| x.as_str())
                .unwrap_or("pool");
            p[req] = json!(a);
            i += 1;
            continue;
        };
        let k = k.replace('-', "_");
        if !props.contains_key(&k) {
            anyhow::bail!(
                "'{}' has no parameter --{}. Parameters: {}",
                spec.name,
                k,
                props.keys().cloned().collect::<Vec<_>>().join(", ")
            );
        }
        let v = rest
            .get(i + 1)
            .ok_or_else(|| anyhow::anyhow!("--{k} needs a value"))?;
        let v = if let Some(f) = v.strip_prefix('@') {
            let t = std::fs::read_to_string(f)?;
            if f.ends_with(".toml") {
                json!(t)
            } else {
                serde_json::from_str(&t)?
            }
        } else {
            serde_json::from_str(v).unwrap_or(json!(v))
        };
        p[k] = v;
        i += 2;
    }
    Ok((p, raw))
}

fn human(op: &str, v: &Value) {
    match op {
        "status" => {
            println!(
                "supervisor: {}   host: {}   version: {}",
                v["supervisor"].as_str().unwrap_or("?"),
                v["host"].as_str().unwrap_or("?"),
                v["version"].as_str().unwrap_or("?")
            );
            let f = &v["fabric"];
            if f["enabled"].as_bool() == Some(true) {
                println!(
                    "computefabric: {} | service {} ({})",
                    if f["reachable"].as_bool() == Some(true) {
                        "reachable"
                    } else {
                        "unreachable"
                    },
                    if f["registered"].as_bool() == Some(true) {
                        "registered"
                    } else {
                        "not registered"
                    },
                    f["service_state"]
                        .as_str()
                        .or(f["last_error"].as_str())
                        .unwrap_or("-")
                );
            }
            for r in v["remotes"].as_array().cloned().unwrap_or_default() {
                println!(
                    "remote {}: {} | {} busy / {} slots | threads {}/{}{}",
                    r["name"].as_str().unwrap_or("?"),
                    if r["reachable"].as_bool() == Some(true) {
                        r["supervisor"].as_str().unwrap_or("reachable").to_string()
                    } else {
                        "UNREACHABLE".to_string()
                    },
                    r["slots_busy"],
                    r["slots_total"],
                    r["threads_allocated"],
                    r["thread_budget"],
                    r["last_error"]
                        .as_str()
                        .map(|e| format!(" | {e}"))
                        .unwrap_or_default()
                );
            }
            let t = &v["telemetry"];
            println!("threads allocated {}/{} budget | runner CPU {:.1} threads | runner RAM {:.0} MB | host CPU {:.0}%", t["threads_allocated"], t["thread_budget"], t["runner_cpu_threads"].as_f64().unwrap_or(0.0), t["runner_mem_mb"].as_f64().unwrap_or(0.0), t["host_cpu_percent"].as_f64().unwrap_or(0.0));
            println!(
                "{:<26} {:<6} {:<12} {:<7} {:<6} {:<8} DETAIL",
                "SLOT", "MODE", "STATE", "CPUS", "HEALTH", "JOBS"
            );
            for s in v["slots"].as_array().cloned().unwrap_or_default() {
                let h = match s["health"]["passed"].as_bool() {
                    Some(true) => "pass",
                    Some(false) => "FAIL",
                    None => "-",
                };
                println!(
                    "{:<26} {:<6} {:<12} {:<7} {:<6} {:<8} {}",
                    s["name"].as_str().unwrap_or(""),
                    s["mode"].as_str().unwrap_or(""),
                    s["state"].as_str().unwrap_or(""),
                    s["cpus"].as_str().unwrap_or(""),
                    h,
                    s["jobs_done"],
                    s["detail"].as_str().unwrap_or("")
                );
            }
            if let Some(p) = v["config_problems"].as_array() {
                for x in p {
                    println!("CONFIG PROBLEM: {}", x.as_str().unwrap_or(""));
                }
            }
        }
        "fleet" => {
            println!(
                "{:<14} {:<12} {:<12} {:<18} {:<12} POOLS",
                "HOST", "STATE", "SLOTS b/i/t", "THREADS", "RAM"
            );
            for h in v["hosts"].as_array().cloned().unwrap_or_default() {
                let ok = h["reachable"].as_bool() == Some(true);
                let state = if h["enabled"].as_bool() == Some(false) {
                    "disabled".to_string()
                } else if ok {
                    h["supervisor"].as_str().unwrap_or("?").to_string()
                } else {
                    "UNREACHABLE".to_string()
                };
                let pools: Vec<String> = h["pools"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .map(|p| p["id"].as_str().unwrap_or("?").to_string())
                    .collect();
                println!(
                    "{:<14} {:<12} {:<12} {:<18} {:<12} {}{}",
                    format!(
                        "{}{}",
                        h["host"].as_str().unwrap_or("?"),
                        if h["local"].as_bool() == Some(true) {
                            " *"
                        } else {
                            ""
                        }
                    ),
                    state,
                    format!(
                        "{}/{}/{}",
                        h["slots_busy"], h["slots_idle"], h["slots_total"]
                    ),
                    format!("{}/{}", h["threads_allocated"], h["thread_budget"]),
                    format!(
                        "{:.0}/{:.0} MB",
                        h["memory_runner_mb"].as_f64().unwrap_or(0.0),
                        h["memory_budget_mb"].as_f64().unwrap_or(0.0)
                    ),
                    pools.join(", "),
                    if h["stale"].as_bool() == Some(true) {
                        "  (last known)"
                    } else {
                        ""
                    }
                );
                if let (false, Some(e)) = (ok, h["error"].as_str()) {
                    println!("               {e}");
                }
            }
        }
        "logs" => {
            for l in v["lines"].as_array().cloned().unwrap_or_default() {
                println!("{}", l.as_str().unwrap_or(""));
            }
        }
        "events" => {
            for e in v.as_array().cloned().unwrap_or_default() {
                println!(
                    "{} [{}] {:<9} {:<26} {}",
                    e["at"].as_str().unwrap_or(""),
                    e["level"].as_str().unwrap_or(""),
                    e["kind"].as_str().unwrap_or(""),
                    e["slot"].as_str().unwrap_or("-"),
                    e["message"].as_str().unwrap_or("")
                );
            }
        }
        _ => println!("{}", serde_json::to_string_pretty(v).unwrap()),
    }
}

async fn client_or_start() -> anyhow::Result<Client> {
    if let Ok(c) = Client::discover() {
        if c.ping().await {
            return Ok(c);
        }
    }
    // Not running: start the service (sibling autorunnersd.exe) and wait for it.
    let exe = std::env::current_exe()?.with_file_name(if cfg!(windows) {
        "autorunnersd.exe"
    } else {
        "autorunnersd"
    });
    std::process::Command::new(&exe).spawn().map_err(|e| {
        anyhow::anyhow!(
            "AutoRunners service is not running and {} could not be started: {e}",
            exe.display()
        )
    })?;
    for _ in 0..30 {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        if let Ok(c) = Client::discover() {
            if c.ping().await {
                return Ok(c);
            }
        }
    }
    anyhow::bail!("AutoRunners service did not come up")
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args[0] == "help" || args[0] == "--help" || args[0] == "-h" {
        usage();
        return;
    }
    if args[0] == "--version" {
        println!("{}", ar_core::VERSION);
        return;
    }
    let code = match run(args).await {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("error: {e:#}");
            1
        }
    };
    std::process::exit(code);
}

async fn run(mut args: Vec<String>) -> anyhow::Result<()> {
    if args[0] == "mcp" {
        return mcp_stdio::run().await;
    }
    if args[0] == "acp" {
        return acp_agent::run().await;
    }
    if args[0] == "power" && args.get(1).map(|s| s.as_str()) == Some("resume") {
        args.remove(0);
        args[0] = "simulate_resume".into();
    }
    let name = args[0].replace('-', "_");
    let spec = ar_core::ops::find(&name)
        .ok_or_else(|| anyhow::anyhow!("unknown command '{}'. Run `autorunners help`.", args[0]))?;
    let (params, raw) = parse_params(&spec, &args[1..])?;
    if let Err(e) = ar_core::ops::check_confirm(&name, &params) {
        anyhow::bail!(e);
    }
    let c = if name == "simulate_resume" {
        client_or_start().await?
    } else {
        Client::discover()?
    };
    let v = c.op(&name, params).await?;
    if raw {
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        human(&name, &v);
    }
    Ok(())
}

mod acp_agent;
mod mcp_stdio;
