use super::*;
use serde_json::{json, Value};

fn pools_of(config: &Value) -> Vec<Value> {
    config["config"]["pools"]
        .as_array()
        .cloned()
        .unwrap_or_else(|| config["pools"].as_array().cloned().unwrap_or_default())
}

fn arr_of(v: &Value) -> Vec<Value> {
    v.as_array().cloned().unwrap_or_else(|| {
        v["jobs"]
            .as_array()
            .cloned()
            .unwrap_or_else(|| v["events"].as_array().cloned().unwrap_or_default())
    })
}

impl GuiApp {
    /// Every host in the fleet: this one and each `[[remote]]`, with its pools and a way to move a pool.
    pub fn fleet_page(&mut self, ui: &mut egui::Ui) {
        let Some(fleet) = self.fleet.clone() else {
            ui.label(egui::RichText::new("Loading…").color(MUTED));
            return;
        };
        let hosts: Vec<Value> = fleet["hosts"].as_array().cloned().unwrap_or_default();
        let names: Vec<String> = hosts.iter().map(|h| api::txt(&h["host"])).collect();
        if hosts.len() < 2 {
            ui.label(
                egui::RichText::new(
                    "This is the only host. Add another machine's AutoRunners as a [[remote]] (see docs/MULTI-HOST.md) to run jobs there.",
                )
                .color(MUTED),
            );
        }
        for h in &hosts {
            let name = api::txt(&h["host"]);
            let local = h["local"].as_bool() == Some(true);
            let reachable = h["reachable"].as_bool() == Some(true);
            let enabled = h["enabled"].as_bool() != Some(false);
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(&name).strong().size(17.0));
                    badge(ui, if local { "this host" } else { "remote" }, ACCENT);
                    if !enabled {
                        badge(ui, "disabled", MUTED);
                    } else if reachable {
                        badge(ui, &api::txt(&h["supervisor"]), GREEN);
                    } else {
                        badge(ui, "unreachable", RED);
                    }
                    if h["stale"].as_bool() == Some(true) {
                        ui.label(egui::RichText::new("(last known numbers)").small().color(AMBER));
                    }
                    let link = api::txt(&h["link"]);
                    if !link.is_empty() {
                        ui.label(egui::RichText::new(format!("link: {link}")).small().color(MUTED));
                    }
                });
                if let Some(e) = h["error"].as_str() {
                    if !reachable && enabled {
                        ui.label(egui::RichText::new(e).small().color(RED));
                    }
                }
                if h["slots_total"].is_null() {
                    return;
                }
                ui.label(format!(
                    "slots {} busy / {} idle / {} total   threads {}/{}   runner RAM {} of {}   host CPU {:.0}%   RAM {} of {}",
                    h["slots_busy"], h["slots_idle"], h["slots_total"],
                    h["threads_allocated"], h["thread_budget"],
                    api::fmt_mb(api::num(&h["memory_runner_mb"])), api::fmt_mb(api::num(&h["memory_budget_mb"])),
                    api::num(&h["host_cpu_percent"]),
                    api::fmt_mb(api::num(&h["host_mem_used_mb"])), api::fmt_mb(api::num(&h["host_mem_total_mb"])),
                ));
                let pools: Vec<Value> = h["pools"].as_array().cloned().unwrap_or_default();
                for p in pools {
                    let id = api::txt(&p["id"]);
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(&id).strong());
                        ui.label(
                            egui::RichText::new(format!(
                                "{} · {} · {} busy / {} idle of {}",
                                api::txt(&p["repo"]),
                                api::txt(&p["platform"]),
                                p["busy"],
                                p["idle"],
                                p["slots"]
                            ))
                            .color(MUTED),
                        );
                        if !reachable || !enabled {
                            return;
                        }
                        let key = format!("{name}/{id}");
                        let choices: Vec<&String> = names.iter().filter(|n| **n != name).collect();
                        if choices.is_empty() {
                            return;
                        }
                        let cur = self
                            .move_to
                            .get(&key)
                            .cloned()
                            .filter(|c| choices.contains(&c))
                            .unwrap_or_else(|| choices[0].clone());
                        egui::ComboBox::from_id_salt(format!("mv-{key}"))
                            .selected_text(cur.clone())
                            .show_ui(ui, |ui| {
                                for c in &choices {
                                    ui.selectable_value(
                                        self.move_to.entry(key.clone()).or_insert_with(|| cur.clone()),
                                        (*c).clone(),
                                        c.as_str(),
                                    );
                                }
                            });
                        let to = self.move_to.get(&key).cloned().unwrap_or(cur);
                        if ui.button("Move").clicked() {
                            self.gated(ConfirmReq {
                                title: format!("Move pool {id} to {to}?"),
                                body: format!(
                                    "Unregisters {id} from {name} and registers it on {to}. Refused while a job is running. The pool keeps its settings; root, distro and memory may need changing for the new host (use the CLI: autorunners pool-move --overrides)."
                                ),
                                action: ConfirmAction::MovePool {
                                    pool: id.clone(),
                                    from: name.clone(),
                                    to,
                                },
                            });
                        }
                    });
                }
            });
        }
    }
}

impl GuiApp {
    pub fn pools_page(&mut self, ui: &mut egui::Ui) {
        let pools: Vec<Value> = self.config.as_ref().map(pools_of).unwrap_or_default();
        if self.config.is_none() {
            ui.label(egui::RichText::new("Loading pools…").color(MUTED));
            return;
        }
        if pools.is_empty() {
            ui.label(egui::RichText::new("No pools in configuration.").color(MUTED));
            return;
        }
        for pool in &pools {
            let pool_id = api::txt(&pool["id"]);
            if pool_id.is_empty() {
                continue;
            }
            let current_mode = api::txt(&pool["mode"]);
            let enabled = pool["enabled"].as_bool().unwrap_or(true);
            let repo = api::txt(&pool["repo"]);
            let platform = api::txt(&pool["platform"]);
            let distro = api::txt(&pool["distro"]);
            let count = pool["count"].as_u64().unwrap_or(0);
            let threads = pool["threads_per_runner"].as_u64().unwrap_or(0);
            let cur_alloc = (
                pool["priority"].as_i64().unwrap_or(0) as i32,
                pool["max_threads_per_runner"].as_u64().unwrap_or(0) as u32,
            );
            let (mut prio, mut maxt) = *self.alloc_sel.entry(pool_id.clone()).or_insert(cur_alloc);
            let mem = api::fmt_mb(api::num(&pool["memory_mb_per_runner"]));
            let sccache_on = pool["sccache"].as_bool().unwrap_or(false);
            let port = pool["sccache_port"].as_u64().unwrap_or(0);
            let labels = api::label_names(&pool["labels"]);
            let sel = self
                .mode_sel
                .entry(pool_id.clone())
                .or_insert_with(|| current_mode.clone())
                .clone();
            ui.group(|ui| {
                ui.set_min_width(520.0);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(&pool_id).strong().size(16.0));
                    badge(ui, &current_mode, mode_color(&current_mode));
                    if !enabled {
                        badge(ui, "disabled", MUTED);
                    }
                });
                ui.label(
                    egui::RichText::new(format!(
                        "{repo} · {platform}{} · {count} × {threads} threads minimum · {mem} per slot · sccache {}",
                        if distro.is_empty() {
                            String::new()
                        } else {
                            format!(" · {distro}")
                        },
                        if sccache_on {
                            format!("on (port {port}+n)")
                        } else {
                            "off".into()
                        }
                    ))
                    .color(MUTED),
                );
                ui.label(
                    egui::RichText::new(format!(
                        "Labels: {}",
                        if labels.is_empty() {
                            "defaults".to_string()
                        } else {
                            labels.join(", ")
                        }
                    ))
                    .small()
                    .color(MUTED),
                );
                ui.add_space(4.0);
                let en = !self.op_busy;
                ui.horizontal_wrapped(|ui| {
                    if ui.add_enabled(en, egui::Button::new("Start")).clicked() {
                        self.run_op(
                            &format!("Start pool {pool_id}"),
                            "start",
                            json!({"pool": pool_id}),
                        );
                    }
                    if ui.add_enabled(en, egui::Button::new("Pause")).clicked() {
                        self.run_op(
                            &format!("Pause pool {pool_id}"),
                            "pause",
                            json!({"pool": pool_id, "drain": true}),
                        );
                    }
                    if ui.add_enabled(en, egui::Button::new("Resume")).clicked() {
                        self.run_op(
                            &format!("Resume pool {pool_id}"),
                            "resume",
                            json!({"pool": pool_id}),
                        );
                    }
                    if ui.add_enabled(en, egui::Button::new("Health check")).clicked() {
                        self.run_op(
                            &format!("Health check {pool_id}"),
                            "health_check",
                            json!({"pool": pool_id, "full": false}),
                        );
                    }
                    if ui.add_enabled(en, egui::Button::new("Full health check")).clicked() {
                        self.run_op(
                            &format!("Full health check {pool_id}"),
                            "health_check",
                            json!({"pool": pool_id, "full": true}),
                        );
                    }
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Mode:");
                    badge(ui, &current_mode, mode_color(&current_mode));
                    let mut chosen = sel.clone();
                    egui::ComboBox::from_id_salt(format!("mode-{pool_id}"))
                        .selected_text(chosen.clone())
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut chosen, "probe".to_string(), "Probe");
                            ui.selectable_value(&mut chosen, "live".to_string(), "Live");
                        });
                    if chosen != sel {
                        self.mode_sel.insert(pool_id.clone(), chosen.clone());
                    }
                    let differs = chosen != current_mode;
                    if ui
                        .add_enabled(en && differs, egui::Button::new("Apply mode"))
                        .clicked()
                    {
                        self.gated(ConfirmReq {
                            title: format!("Set {pool_id} mode to {chosen}"),
                            body: format!(
                                "Pool {pool_id} will re-register with mode={chosen}. \
                                 Switching to live lets real workflow jobs match these runners; \
                                 probe restricts them to smoke jobs only."
                            ),
                            action: ConfirmAction::PoolMode {
                                pool: pool_id.clone(),
                                mode: chosen.clone(),
                            },
                        });
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("Thread priority:");
                    ui.add(egui::DragValue::new(&mut prio).range(-100..=100));
                    ui.label("Max threads per slot:");
                    ui.add(egui::DragValue::new(&mut maxt).range(0..=64));
                    ui.label(
                        egui::RichText::new("(0 = no maximum)").small().color(MUTED),
                    );
                    self.alloc_sel.insert(pool_id.clone(), (prio, maxt));
                    if ui
                        .add_enabled(en && (prio, maxt) != cur_alloc, egui::Button::new("Apply"))
                        .clicked()
                    {
                        self.run_op(
                            &format!("Pool {pool_id} thread allocation"),
                            "pool_set",
                            json!({"pool": pool_id, "priority": prio, "max_threads_per_runner": maxt}),
                        );
                    }
                });
                ui.label(
                    egui::RichText::new(
                        "Threads per slot above are the guaranteed minimum; with dynamic allocation a busy slot also borrows idle slots' threads, higher priority first.",
                    )
                    .small()
                    .color(MUTED),
                );
            });
            ui.add_space(8.0);
        }
        ui.add_space(6.0);
        ui.label(
            egui::RichText::new("GitHub registrations")
                .strong()
                .size(16.0),
        );
        if self.runners.is_empty() {
            ui.label(egui::RichText::new("No registrations reported.").color(MUTED));
        } else {
            let runners = self.runners.clone();
            for r in &runners {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(api::txt(&r["name"])).strong());
                    let status = api::txt(&r["status"]);
                    let sc = if status == "online" { GREEN } else { MUTED };
                    ui.label(egui::RichText::new(&status).color(sc));
                    if r["busy"].as_bool() == Some(true) {
                        ui.label(egui::RichText::new("busy").color(ACCENT));
                    }
                    ui.label(egui::RichText::new(format!("id {}", r["id"])).color(MUTED));
                    ui.label(
                        egui::RichText::new(api::label_names(&r["labels"]).join(", "))
                            .small()
                            .color(MUTED),
                    );
                });
            }
        }
    }

    pub fn jobs_page(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Filter:");
            let changed = ui
                .add(
                    egui::TextEdit::singleline(&mut self.settings.jobs_filter)
                        .desired_width(280.0)
                        .hint_text("slot or job name…"),
                )
                .changed();
            if changed {
                self.settings.save();
            }
        });
        ui.add_space(8.0);
        let jobs: Vec<Value> = self.jobs.as_ref().map(arr_of).unwrap_or_default();
        let filter = self.settings.jobs_filter.to_lowercase();
        let filtered: Vec<&Value> = jobs
            .iter()
            .filter(|j| {
                filter.is_empty()
                    || api::txt(&j["slot"]).to_lowercase().contains(&filter)
                    || api::txt(&j["name"]).to_lowercase().contains(&filter)
            })
            .collect();
        egui::ScrollArea::horizontal()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Grid::new("jobs_grid")
                    .striped(true)
                    .spacing([10.0, 6.0])
                    .num_columns(8)
                    .show(ui, |ui| {
                        for h in [
                            "Started", "Slot", "Job", "Result", "Verdict", "Duration", "Re-run",
                            "Run ID",
                        ] {
                            ui.label(egui::RichText::new(h).strong().color(MUTED));
                        }
                        ui.end_row();
                        if self.jobs.is_none() {
                            ui.label("Loading…");
                            for _ in 0..7 {
                                ui.label("");
                            }
                            ui.end_row();
                        } else if filtered.is_empty() {
                            ui.label("No jobs match the current filter.");
                            for _ in 0..7 {
                                ui.label("");
                            }
                            ui.end_row();
                        }
                        for j in filtered.iter().rev() {
                            ui.label(api::fmt_time(&api::txt(&j["started"])));
                            ui.label(api::txt(&j["slot"]));
                            ui.label(api::txt(&j["name"]));
                            let res = api::txt(&j["result"]);
                            let rc = match res.as_str() {
                                "Succeeded" => GREEN,
                                "Failed" => RED,
                                "Lost" | "Canceled" | "Killed" => AMBER,
                                _ => MUTED,
                            };
                            badge(ui, &res, rc);
                            let verdict = api::txt(&j["verdict"]);
                            ui.label(if verdict.is_empty() {
                                "—".to_string()
                            } else {
                                verdict
                            });
                            ui.label(api::fmt_dur(j["duration_s"].as_f64()));
                            ui.label(
                                if j["rerun"].as_bool() == Some(true) {
                                    "yes"
                                } else {
                                    "no"
                                }
                                .to_string(),
                            );
                            ui.label(
                                j["run_id"]
                                    .as_u64()
                                    .map(|v| v.to_string())
                                    .unwrap_or_else(|| "—".into()),
                            );
                            ui.end_row();
                        }
                    });
            });
        ui.add_space(12.0);
        ui.group(|ui| {
            ui.label(
                egui::RichText::new("Re-run infrastructure failures")
                    .strong()
                    .size(15.0),
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label("Repo:");
                ui.add(egui::TextEdit::singleline(&mut self.rerun_repo).desired_width(260.0));
            });
            ui.horizontal(|ui| {
                ui.label("Run ID:");
                ui.add(egui::DragValue::new(&mut self.rerun_id).range(1..=u64::MAX));
                ui.checkbox(&mut self.rerun_dry, "Dry run (classify only)");
            });
            ui.add_space(4.0);
            let ready = !self.op_busy && self.rerun_id > 0 && !self.rerun_repo.trim().is_empty();
            if ui
                .add_enabled(ready, egui::Button::new("Re-run infra failures"))
                .clicked()
            {
                let label = format!(
                    "Re-run infra failures ({} run {})",
                    self.rerun_repo.trim(),
                    self.rerun_id
                );
                let params = json!({
                    "repo": self.rerun_repo.trim(),
                    "run_id": self.rerun_id,
                    "dry_run": self.rerun_dry,
                });
                self.run_op(&label, "rerun_infra", params);
            }
            if let Some(res) = &self.rerun_result {
                let res = res.clone();
                egui::CollapsingHeader::new("Last re-run result")
                    .default_open(true)
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new(res).monospace().small());
                    });
            }
        });
    }

    pub fn events_page(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Kind:");
            let mut kind = self.settings.events_kind.clone();
            egui::ComboBox::from_id_salt("events-kind")
                .selected_text(if kind.is_empty() {
                    "All kinds".to_string()
                } else {
                    kind.clone()
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut kind, String::new(), "All kinds");
                    for k in [
                        "lifecycle",
                        "health",
                        "job",
                        "recovery",
                        "power",
                        "alloc",
                        "config",
                        "interface",
                        "error",
                    ] {
                        ui.selectable_value(&mut kind, k.to_string(), k);
                    }
                });
            if kind != self.settings.events_kind {
                self.settings.events_kind = kind;
                self.settings.save();
                self.fetch_secondary_now();
            }
            if ui.button("Refresh").clicked() {
                self.fetch_secondary_now();
            }
        });
        ui.add_space(8.0);
        let events: Vec<Value> = self.events.as_ref().map(arr_of).unwrap_or_default();
        if self.events.is_none() {
            ui.label(egui::RichText::new("Loading…").color(MUTED));
            return;
        }
        if events.is_empty() {
            ui.label(egui::RichText::new("No events.").color(MUTED));
            return;
        }
        for e in &events {
            ui.horizontal(|ui| {
                ui.monospace(api::fmt_time(&api::txt(&e["at"])));
                badge(ui, &api::txt(&e["kind"]), ACCENT);
                let level = api::txt(&e["level"]);
                let lc = match level.as_str() {
                    "error" => RED,
                    "warn" => AMBER,
                    _ => MUTED,
                };
                badge(ui, &level, lc);
                let slot = api::txt(&e["slot"]);
                ui.label(
                    egui::RichText::new(if slot.is_empty() {
                        "—".to_string()
                    } else {
                        slot
                    })
                    .color(MUTED),
                );
            });
            ui.label(api::txt(&e["message"]));
            ui.separator();
        }
    }

    pub fn operations_page(&mut self, ui: &mut egui::Ui) {
        let en = !self.op_busy;
        ui.group(|ui| {
            ui.label(egui::RichText::new("Recovery").strong().size(15.0));
            ui.label(
                egui::RichText::new(
                    "Scan recent failed jobs and re-run only infrastructure failures (real failures are left alone).",
                )
                .small()
                .color(MUTED),
            );
            ui.add_space(4.0);
            if ui.add_enabled(en, egui::Button::new("Scan for infra failures")).clicked() {
                self.run_op("Recovery scan", "recovery_scan", json!({}));
            }
        });
        ui.add_space(10.0);
        ui.group(|ui| {
            ui.label(egui::RichText::new("Power simulation").strong().size(15.0));
            ui.label(
                egui::RichText::new(
                    "Runs the exact handlers Windows calls on sleep/wake. Every slot stops or resumes.",
                )
                .small()
                .color(MUTED),
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.add_enabled(en, egui::Button::new("Simulate sleep")).clicked() {
                    self.gated(ConfirmReq {
                        title: "Simulate sleep".into(),
                        body: "All slots will stop as if the PC is going to sleep, then health-check and re-register on wake."
                            .into(),
                        action: ConfirmAction::PowerSuspend,
                    });
                }
                if ui.add_enabled(en, egui::Button::new("Simulate wake")).clicked() {
                    self.gated(ConfirmReq {
                        title: "Simulate wake".into(),
                        body: "All slots will resume as if the PC just woke up: network wait, health check, restart."
                            .into(),
                        action: ConfirmAction::PowerResume,
                    });
                }
            });
        });
        ui.add_space(10.0);
        ui.group(|ui| {
            ui.label(egui::RichText::new("Stop now").strong().color(RED).size(15.0));
            ui.label(
                egui::RichText::new(
                    "Stops slots immediately. Running jobs are killed and re-run as infrastructure failures.",
                )
                .small()
                .color(MUTED),
            );
            ui.add_space(4.0);
            let pools: Vec<Value> = self
                .config
                .as_ref()
                .map(pools_of)
                .unwrap_or_default();
            let mut chosen = self.stop_pool.clone();
            ui.horizontal(|ui| {
                ui.label("Pool:");
                egui::ComboBox::from_id_salt("stop-pool")
                    .selected_text(if chosen.is_empty() {
                        "All pools".to_string()
                    } else {
                        chosen.clone()
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut chosen, String::new(), "All pools");
                        for p in &pools {
                            let id = api::txt(&p["id"]);
                            if !id.is_empty() {
                                ui.selectable_value(&mut chosen, id.clone(), id);
                            }
                        }
                    });
            });
            self.stop_pool = chosen;
            ui.add_space(4.0);
            let label = if self.stop_pool.is_empty() {
                "Stop all pools now".to_string()
            } else {
                format!("Stop pool {} now", self.stop_pool)
            };
            if ui
                .add_enabled(en, egui::Button::new(egui::RichText::new("Stop now").color(RED)))
                .clicked()
            {
                let pool = if self.stop_pool.is_empty() {
                    None
                } else {
                    Some(self.stop_pool.clone())
                };
                self.gated(ConfirmReq {
                    title: "Stop now".into(),
                    body: format!(
                        "{label}. Running jobs are killed and re-run as infrastructure failures."
                    ),
                    action: ConfirmAction::StopPool(pool),
                });
            }
        });
        ui.add_space(10.0);
        ui.group(|ui| {
            ui.label(egui::RichText::new("API token").strong().size(15.0));
            ui.label(
                egui::RichText::new(
                    "Rotating invalidates the current token. Clients re-read the token file on every call, so this GUI keeps working; other clients pick up the new token automatically.",
                )
                .small()
                .color(MUTED),
            );
            ui.add_space(4.0);
            if ui.add_enabled(en, egui::Button::new("Rotate token")).clicked() {
                self.gated(ConfirmReq {
                    title: "Rotate API token".into(),
                    body: "The current bearer token will be invalidated and replaced. Anything holding the old token stops working until it re-reads the token file."
                        .into(),
                    action: ConfirmAction::TokenRotate,
                });
            }
        });
        ui.add_space(10.0);
        ui.group(|ui| {
            ui.label(egui::RichText::new("Autostart").strong().size(15.0));
            ui.label(
                egui::RichText::new("Installs the logon and wake scheduled tasks for this user.")
                    .small()
                    .color(MUTED),
            );
            ui.add_space(4.0);
            if ui
                .add_enabled(en, egui::Button::new("Install autostart tasks"))
                .clicked()
            {
                self.run_op(
                    "Install autostart tasks",
                    "autostart",
                    json!({"install": true}),
                );
            }
        });
    }

    pub fn interfaces_page(&mut self, ui: &mut egui::Ui) {
        let list: Vec<Value> = self.interfaces.as_ref().map(arr_of).unwrap_or_default();
        if self.interfaces.is_none() {
            ui.label(egui::RichText::new("Loading…").color(MUTED));
            return;
        }
        if list.is_empty() {
            ui.label(egui::RichText::new("No interfaces reported.").color(MUTED));
            return;
        }
        for i in &list {
            let on = i["enabled"].as_bool() == Some(true);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("•")
                        .strong()
                        .color(if on { GREEN } else { MUTED }),
                );
                ui.label(egui::RichText::new(api::txt(&i["title"])).strong());
                ui.label(
                    egui::RichText::new(format!(
                        "{} · {}",
                        api::txt(&i["transport"]),
                        api::txt(&i["endpoint"])
                    ))
                    .color(MUTED),
                );
            });
            let notes = api::txt(&i["notes"]);
            if !notes.is_empty() {
                ui.label(egui::RichText::new(notes).small().color(MUTED));
            }
            ui.separator();
        }
    }

    pub fn settings_page(&mut self, ui: &mut egui::Ui) {
        ui.group(|ui| {
            ui.label(egui::RichText::new("Refresh").strong().size(15.0));
            let mut changed = false;
            changed |= ui
                .checkbox(&mut self.settings.auto_refresh, "Auto-refresh data")
                .changed();
            ui.add_enabled(
                self.settings.auto_refresh,
                egui::Slider::new(&mut self.settings.refresh_secs, 1..=30).text("seconds"),
            );
            if changed {
                self.settings.save();
            }
            ui.label(
                egui::RichText::new(
                    "Status polls at this interval; jobs/events/interfaces at 5× (min 10 s).",
                )
                .small()
                .color(MUTED),
            );
        });
        ui.add_space(10.0);
        ui.group(|ui| {
            ui.label(egui::RichText::new("Appearance").strong().size(15.0));
            let mut theme = self.settings.theme;
            let mut changed = false;
            changed |= ui.radio_value(&mut theme, Theme::Dark, "Dark").changed();
            changed |= ui.radio_value(&mut theme, Theme::Light, "Light").changed();
            if changed && theme != self.settings.theme {
                self.settings.theme = theme;
                apply_theme(ui.ctx(), theme);
                self.settings.save();
            }
        });
        ui.add_space(10.0);
        ui.group(|ui| {
            ui.label(egui::RichText::new("Safety").strong().size(15.0));
            if ui
                .checkbox(
                    &mut self.settings.confirm_destructive,
                    "Confirm destructive operations",
                )
                .changed()
            {
                self.settings.save();
            }
            ui.label(
                egui::RichText::new(
                    "Stop, token rotation, power simulation and live-mode switches ask for confirmation here. The daemon still enforces confirm=true server-side on every interface.",
                )
                .small()
                .color(MUTED),
            );
        });
        ui.add_space(10.0);
        ui.group(|ui| {
            ui.label(egui::RichText::new("Connection").strong().size(15.0));
            ui.horizontal(|ui| {
                ui.label("Endpoint override:");
                let changed = ui
                    .add(
                        egui::TextEdit::singleline(&mut self.settings.endpoint_override)
                            .desired_width(340.0)
                            .hint_text("http://127.0.0.1:47800 (empty = auto-discover)"),
                    )
                    .changed();
                if changed {
                    self.settings.save();
                    self.fetch_status_now();
                }
            });
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("API token file:").color(MUTED));
                ui.monospace(ar_core::client::token_path().display().to_string());
                let present = api::token_present();
                Self::chip(
                    ui,
                    "Token",
                    if present { "present" } else { "missing" },
                    if present { GREEN } else { AMBER },
                );
            });
        });
        ui.add_space(10.0);
        self.allocation_group(ui);
        ui.add_space(10.0);
        self.fabric_group(ui);
        ui.add_space(10.0);
        ui.group(|ui| {
            ui.label(egui::RichText::new("Defaults").strong().size(15.0));
            ui.label(
                egui::RichText::new(format!("Settings file: {}", Settings::path().display()))
                    .small()
                    .color(MUTED),
            );
            ui.add_space(4.0);
            if ui.button("Reset defaults").clicked() {
                let ws = self.settings.window_size;
                self.settings = Settings::default();
                self.settings.window_size = ws;
                apply_theme(ui.ctx(), self.settings.theme);
                self.settings.save();
                self.toast("Settings reset to defaults", false);
                self.fetch_status_now();
                self.fetch_secondary_now();
            }
        });
    }

    /// Settings: dynamic thread allocation on/off (the minimums stay guaranteed either way).
    fn allocation_group(&mut self, ui: &mut egui::Ui) {
        let t = self
            .status
            .as_ref()
            .map(|s| s["telemetry"].clone())
            .unwrap_or(Value::Null);
        let mode = api::txt(&t["allocation_mode"]);
        ui.group(|ui| {
            ui.label(egui::RichText::new("Thread allocation").strong().size(15.0));
            let mut on = mode != "static";
            if ui
                .add_enabled(
                    !self.op_busy && !mode.is_empty(),
                    egui::Checkbox::new(&mut on, "Dynamic: busy slots borrow the threads idle slots are not using"),
                )
                .changed()
            {
                self.run_op(
                    "Thread allocation",
                    "allocation_set",
                    json!({"mode": if on { "dynamic" } else { "static" }}),
                );
            }
            ui.label(
                egui::RichText::new(format!(
                    "Mode: {}. Every slot keeps at least its pool's threads per runner either way. Switching restarts idle slots (a running job finishes first). Static pins each slot to its own CPUs for good.",
                    if mode.is_empty() { "unknown" } else { &mode }
                ))
                .small()
                .color(MUTED),
            );
        });
    }

    /// Settings: the optional ComputeFabric registration (on/off, node url, token file) and where it stands.
    fn fabric_group(&mut self, ui: &mut egui::Ui) {
        let fab = self
            .status
            .as_ref()
            .map(|s| s["fabric"].clone())
            .unwrap_or(Value::Null);
        if self.fabric_edit.is_none() && fab.is_object() {
            self.fabric_edit = Some((api::txt(&fab["url"]), api::txt(&fab["token_file"])));
        }
        let enabled = fab["enabled"].as_bool() == Some(true);
        ui.group(|ui| {
            ui.label(egui::RichText::new("ComputeFabric").strong().size(15.0));
            let mut on = enabled;
            if ui
                .checkbox(&mut on, "Register with the local ComputeFabric node")
                .changed()
            {
                self.run_op(
                    "ComputeFabric",
                    "fabric_set",
                    json!({"enabled": on}),
                );
            }
            let mut apply = false;
            if let Some((url, token)) = self.fabric_edit.as_mut() {
                ui.horizontal(|ui| {
                    ui.label("Node url:");
                    ui.add(
                        egui::TextEdit::singleline(url)
                            .desired_width(340.0)
                            .hint_text("http://127.0.0.1:7878"),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("Token file:");
                    ui.add(
                        egui::TextEdit::singleline(token)
                            .desired_width(340.0)
                            .hint_text("path to the node's API token (empty = none)"),
                    );
                });
                apply = ui.button("Apply").clicked();
            }
            if apply {
                if let Some((url, token)) = self.fabric_edit.clone() {
                    self.run_op(
                        "ComputeFabric",
                        "fabric_set",
                        json!({"url": url, "token_file": token}),
                    );
                }
            }
            if enabled {
                let registered = fab["registered"].as_bool() == Some(true);
                let reachable = fab["reachable"].as_bool() == Some(true);
                ui.horizontal(|ui| {
                    Self::chip(
                        ui,
                        "Node",
                        if reachable { "reachable" } else { "unreachable" },
                        if reachable { GREEN } else { AMBER },
                    );
                    Self::chip(
                        ui,
                        "Service",
                        if registered { "registered" } else { "not registered" },
                        if registered { GREEN } else { AMBER },
                    );
                    if registered {
                        ui.label(
                            egui::RichText::new(format!(
                                "state: {}",
                                api::txt(&fab["service_state"])
                            ))
                            .color(MUTED),
                        );
                    }
                });
                let err = api::txt(&fab["last_error"]);
                if !err.is_empty() {
                    ui.label(egui::RichText::new(err).small().color(AMBER));
                }
            }
            ui.label(
                egui::RichText::new(
                    "Registers AutoRunners as the process service `autorunners` (stopped; the node never starts a second copy). The program must be listed in the node's worker.programs before the service can be started.",
                )
                .small()
                .color(MUTED),
            );
        });
    }

    pub fn config_page(&mut self, ui: &mut egui::Ui) {
        let Some(cfg) = self.config.clone() else {
            ui.label(egui::RichText::new("Loading configuration…").color(MUTED));
            return;
        };
        let toml = cfg["toml"]
            .as_str()
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                serde_json::to_string_pretty(&cfg["config"]).unwrap_or_else(|_| cfg.to_string())
            });
        let json_text =
            serde_json::to_string_pretty(&cfg["config"]).unwrap_or_else(|_| cfg.to_string());
        ui.horizontal(|ui| {
            if ui.button("Copy TOML").clicked() {
                ui.ctx().copy_text(toml.clone());
                self.toast("TOML copied to clipboard", false);
            }
            if ui.button("Copy JSON").clicked() {
                ui.ctx().copy_text(json_text.clone());
                self.toast("JSON copied to clipboard", false);
            }
            ui.label(
                egui::RichText::new("Read-only — edit via config file or pool_set.")
                    .small()
                    .color(MUTED),
            );
        });
        ui.add_space(8.0);
        let mut view = toml;
        ui.add(
            egui::TextEdit::multiline(&mut view)
                .font(egui::FontId::monospace(13.0))
                .desired_rows(30)
                .desired_width(f32::INFINITY)
                .interactive(false),
        );
    }
}
