#![cfg_attr(windows, windows_subsystem = "windows")]
mod api;
mod pages;

use api::{FetchMsg, Settings, Theme};
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

pub const GREEN: egui::Color32 = egui::Color32::from_rgb(52, 211, 153);
pub const AMBER: egui::Color32 = egui::Color32::from_rgb(251, 191, 36);
pub const RED: egui::Color32 = egui::Color32::from_rgb(248, 113, 113);
pub const ACCENT: egui::Color32 = egui::Color32::from_rgb(56, 189, 248);
pub const MUTED: egui::Color32 = egui::Color32::from_rgb(147, 163, 184);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    Dashboard,
    Fleet,
    Pools,
    Jobs,
    Events,
    Operations,
    Interfaces,
    Settings,
    Config,
}

impl Page {
    fn all() -> [Page; 9] {
        [
            Self::Dashboard,
            Self::Fleet,
            Self::Pools,
            Self::Jobs,
            Self::Events,
            Self::Operations,
            Self::Interfaces,
            Self::Settings,
            Self::Config,
        ]
    }
    fn title(self) -> &'static str {
        match self {
            Self::Dashboard => "Dashboard",
            Self::Fleet => "Fleet",
            Self::Pools => "Pools",
            Self::Jobs => "Jobs",
            Self::Events => "Events",
            Self::Operations => "Operations",
            Self::Interfaces => "Interfaces",
            Self::Settings => "Settings",
            Self::Config => "Config",
        }
    }
    fn id(self) -> &'static str {
        match self {
            Self::Dashboard => "dashboard",
            Self::Fleet => "fleet",
            Self::Pools => "pools",
            Self::Jobs => "jobs",
            Self::Events => "events",
            Self::Operations => "operations",
            Self::Interfaces => "interfaces",
            Self::Settings => "settings",
            Self::Config => "config",
        }
    }
    fn from_id(s: &str) -> Self {
        Self::all()
            .into_iter()
            .find(|p| p.id() == s)
            .unwrap_or(Self::Dashboard)
    }
    fn key(self) -> egui::Key {
        match self {
            Self::Dashboard => egui::Key::Home,
            Self::Fleet => egui::Key::F10,
            Self::Pools => egui::Key::F2,
            Self::Jobs => egui::Key::F3,
            Self::Events => egui::Key::F4,
            Self::Operations => egui::Key::F6,
            Self::Interfaces => egui::Key::F7,
            Self::Settings => egui::Key::F8,
            Self::Config => egui::Key::F9,
        }
    }
}

struct Toast {
    msg: String,
    err: bool,
    at: Instant,
}

#[derive(Clone)]
pub enum ConfirmAction {
    StopPool(Option<String>),
    TokenRotate,
    PowerSuspend,
    PowerResume,
    PoolMode {
        pool: String,
        mode: String,
    },
    MovePool {
        pool: String,
        from: String,
        to: String,
    },
}

#[derive(Clone)]
pub struct ConfirmReq {
    title: String,
    body: String,
    action: ConfirmAction,
}

pub struct GuiApp {
    settings: Settings,
    runtime: tokio::runtime::Runtime,
    tx: Sender<FetchMsg>,
    rx: Receiver<FetchMsg>,
    page: Page,
    status: Option<Value>,
    config: Option<Value>,
    jobs: Option<Value>,
    events: Option<Value>,
    interfaces: Option<Value>,
    fleet: Option<Value>,
    /// Fleet page: the target host chosen per pool id.
    move_to: BTreeMap<String, String>,
    runners: Vec<Value>,
    token_ok: bool,
    reachable: bool,
    last_error: Option<String>,
    status_busy: bool,
    secondary_busy: bool,
    op_busy: bool,
    op_label: String,
    last_status: Instant,
    last_secondary: Instant,
    last_window_save: Instant,
    cpu_hist: VecDeque<f64>,
    host_hist: VecDeque<f64>,
    toasts: Vec<Toast>,
    confirm: Option<ConfirmReq>,
    confirm_checked: bool,
    rerun_repo: String,
    rerun_id: u64,
    rerun_dry: bool,
    rerun_result: Option<String>,
    stop_pool: String,
    mode_sel: BTreeMap<String, String>,
    /// Pool id -> (priority, max threads per slot; 0 = none) being edited on the Pools page.
    alloc_sel: BTreeMap<String, (i32, u32)>,
    /// The ComputeFabric url and token file being edited; filled from the daemon's status the first time it arrives.
    fabric_edit: Option<(String, String)>,
}

fn apply_theme(ctx: &egui::Context, theme: Theme) {
    let mut v = match theme {
        Theme::Dark => egui::Visuals::dark(),
        Theme::Light => egui::Visuals::light(),
    };
    v.selection.bg_fill = egui::Color32::from_rgb(21, 101, 192);
    ctx.set_visuals(v);
}

pub fn state_color(s: &str) -> egui::Color32 {
    match s {
        "idle" => GREEN,
        "busy" => ACCENT,
        "paused" | "suspended" => AMBER,
        "quarantined" | "stopped" => RED,
        _ => MUTED,
    }
}

pub fn mode_color(s: &str) -> egui::Color32 {
    match s {
        "live" => GREEN,
        "probe" => AMBER,
        _ => MUTED,
    }
}

pub fn badge(ui: &mut egui::Ui, text: &str, color: egui::Color32) {
    ui.label(egui::RichText::new(text).strong().color(color));
}

impl GuiApp {
    fn new(cc: &eframe::CreationContext<'_>, settings: Settings) -> Self {
        apply_theme(&cc.egui_ctx, settings.theme);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let (tx, rx) = mpsc::channel();
        let page = Page::from_id(&settings.page);
        let token_ok = api::token_present();
        let mut app = Self {
            settings,
            runtime,
            tx,
            rx,
            page,
            status: None,
            config: None,
            jobs: None,
            events: None,
            interfaces: None,
            fleet: None,
            move_to: BTreeMap::new(),
            runners: Vec::new(),
            token_ok,
            reachable: false,
            last_error: None,
            status_busy: false,
            secondary_busy: false,
            op_busy: false,
            op_label: String::new(),
            last_status: Instant::now(),
            last_secondary: Instant::now(),
            last_window_save: Instant::now(),
            cpu_hist: VecDeque::new(),
            host_hist: VecDeque::new(),
            toasts: Vec::new(),
            confirm: None,
            confirm_checked: false,
            rerun_repo: "LoopyLuci/TransferDaemon".into(),
            rerun_id: 0,
            rerun_dry: true,
            rerun_result: None,
            stop_pool: String::new(),
            mode_sel: BTreeMap::new(),
            alloc_sel: BTreeMap::new(),
            fabric_edit: None,
        };
        app.fetch_status_now();
        app.fetch_secondary_now();
        app
    }

    fn handle(&self) -> tokio::runtime::Handle {
        self.runtime.handle().clone()
    }

    fn goto(&mut self, page: Page) {
        self.page = page;
        self.settings.page = page.id().into();
        self.settings.save();
    }

    fn fetch_status_now(&mut self) {
        if self.status_busy {
            return;
        }
        self.status_busy = true;
        self.last_status = Instant::now();
        self.token_ok = api::token_present();
        api::fetch_status(
            &self.handle(),
            self.tx.clone(),
            self.settings.endpoint_override.clone(),
        );
    }

    fn fetch_secondary_now(&mut self) {
        if self.secondary_busy {
            return;
        }
        self.secondary_busy = true;
        self.last_secondary = Instant::now();
        api::fetch_secondary(
            &self.handle(),
            self.tx.clone(),
            self.settings.endpoint_override.clone(),
            self.settings.events_kind.clone(),
        );
    }

    pub fn toast(&mut self, msg: impl Into<String>, err: bool) {
        self.toasts.push(Toast {
            msg: msg.into(),
            err,
            at: Instant::now(),
        });
        while self.toasts.len() > 5 {
            self.toasts.remove(0);
        }
    }

    pub fn run_op(&mut self, label: &str, op: &str, params: Value) {
        if self.op_busy {
            self.toast("Another operation is still running…", true);
            return;
        }
        self.op_busy = true;
        self.op_label = label.to_string();
        api::run_op(
            &self.handle(),
            self.tx.clone(),
            self.settings.endpoint_override.clone(),
            label.to_string(),
            op.to_string(),
            params,
        );
    }

    pub fn gated(&mut self, req: ConfirmReq) {
        if self.settings.confirm_destructive {
            self.confirm = Some(req);
            self.confirm_checked = false;
        } else {
            self.execute_confirm(req.action);
        }
    }

    fn execute_confirm(&mut self, action: ConfirmAction) {
        match action {
            ConfirmAction::StopPool(pool) => {
                let mut p = json!({"confirm": true});
                if let Some(pool) = pool {
                    p["pool"] = json!(pool);
                }
                self.run_op("Stop now", "stop", p);
            }
            ConfirmAction::TokenRotate => {
                self.run_op("Rotate token", "token_rotate", json!({"confirm": true}));
            }
            ConfirmAction::PowerSuspend => {
                self.run_op("Simulate sleep", "simulate_suspend", json!({}));
            }
            ConfirmAction::PowerResume => {
                self.run_op(
                    "Simulate wake",
                    "simulate_resume",
                    json!({"reason": "GUI power simulation"}),
                );
            }
            ConfirmAction::PoolMode { pool, mode } => {
                let label = format!("Set {pool} mode={mode}");
                self.run_op(&label, "pool_set", json!({"pool": pool, "mode": mode}));
            }
            ConfirmAction::MovePool { pool, from, to } => {
                let label = format!("Pool {pool}: move {from} to {to}");
                self.run_op(
                    &label,
                    "pool_move",
                    json!({"pool": pool, "host": from, "to": to, "confirm": true}),
                );
            }
        }
    }

    fn poll_messages(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                FetchMsg::Status(Ok(v)) => {
                    self.status_busy = false;
                    self.reachable = true;
                    self.last_error = None;
                    self.token_ok = api::token_present();
                    let t = &v["telemetry"];
                    self.cpu_hist.push_back(api::num(&t["runner_cpu_threads"]));
                    self.host_hist.push_back(api::num(&t["host_cpu_percent"]));
                    while self.cpu_hist.len() > 120 {
                        self.cpu_hist.pop_front();
                    }
                    while self.host_hist.len() > 120 {
                        self.host_hist.pop_front();
                    }
                    self.status = Some(v);
                }
                FetchMsg::Status(Err(e)) => {
                    self.status_busy = false;
                    self.reachable = false;
                    self.last_error = Some(e);
                }
                FetchMsg::Secondary(d) => {
                    self.secondary_busy = false;
                    self.config = d.config;
                    self.jobs = d.jobs;
                    self.events = d.events;
                    self.interfaces = d.interfaces;
                    self.fleet = d.fleet;
                    self.runners = d.runners;
                }
                FetchMsg::OpDone { label, result } => {
                    self.op_busy = false;
                    match result {
                        Ok(v) => {
                            if label.starts_with("Re-run infra failures") {
                                self.rerun_result =
                                    Some(serde_json::to_string_pretty(&v).unwrap_or_default());
                            }
                            self.toast(format!("{label}: done"), false);
                            if label.starts_with("Pool ") || label.starts_with("Thread allocation")
                            {
                                self.fetch_secondary_now();
                            }
                        }
                        Err(e) => self.toast(format!("{label}: {e}"), true),
                    }
                    self.fetch_status_now();
                }
            }
        }
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        if self.confirm.is_some() {
            return;
        }
        let refresh = ctx.input(|i| {
            i.key_pressed(egui::Key::F5) || (i.modifiers.ctrl && i.key_pressed(egui::Key::R))
        });
        if refresh {
            self.fetch_status_now();
            self.fetch_secondary_now();
            return;
        }
        for p in Page::all() {
            if ctx.input(|i| i.key_pressed(p.key())) {
                self.goto(p);
                break;
            }
        }
    }

    fn endpoint_label(&self) -> String {
        let o = self.settings.endpoint_override.trim();
        if o.is_empty() {
            "auto-discover".to_string()
        } else {
            o.to_string()
        }
    }

    fn render_nav(&mut self, ui: &mut egui::Ui) {
        ui.add_space(8.0);
        ui.set_width(180.0);
        ui.label(egui::RichText::new("AutoRunners").strong().size(20.0));
        ui.label(
            egui::RichText::new("runner supervisor")
                .color(MUTED)
                .small(),
        );
        ui.add_space(8.0);
        ui.separator();
        for p in Page::all() {
            let selected = self.page == p;
            let resp = ui.add(
                egui::Button::new(p.title())
                    .selected(selected)
                    .min_size(egui::vec2(168.0, 26.0)),
            );
            if resp.clicked() {
                self.goto(p);
                break;
            }
        }
        rc(ui);
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            ui.label(
                egui::RichText::new("F10 Fleet · F2 Pools · F3 Jobs · F4 Events · F6 Ops · F7 Interfaces · F8 Settings · F9 Config · F5 Refresh")
                    .small()
                    .color(MUTED),
            );
            ui.label(
                egui::RichText::new(format!("endpoint: {}", self.endpoint_label()))
                    .small()
                    .color(MUTED),
            );
        });
        fn rc(_ui: &mut egui::Ui) {}
    }

    fn render_topbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(self.page.title()).strong().size(18.0));
            ui.add_space(8.0);
            if self.reachable {
                ui.label(egui::RichText::new("Ready").strong().color(GREEN));
            } else {
                ui.label(egui::RichText::new("Starting...").strong().color(AMBER));
            }
            if let Some(st) = &self.status {
                ui.label(
                    egui::RichText::new(format!(
                        "{} · supervisor {} · v{}",
                        api::txt(&st["host"]),
                        api::txt(&st["supervisor"]),
                        api::txt(&st["version"])
                    ))
                    .color(MUTED),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Refresh").clicked() {
                    self.fetch_status_now();
                    self.fetch_secondary_now();
                }
                if self.status_busy || self.secondary_busy || self.op_busy {
                    ui.spinner();
                    if self.op_busy && !self.op_label.is_empty() {
                        ui.label(egui::RichText::new(&self.op_label).small().color(MUTED));
                    }
                }
            });
        });
    }

    fn render_toasts(&mut self, ctx: &egui::Context) {
        self.toasts
            .retain(|t| t.at.elapsed() < Duration::from_secs(6));
        if self.toasts.is_empty() {
            return;
        }
        let toasts: Vec<(String, bool)> =
            self.toasts.iter().map(|t| (t.msg.clone(), t.err)).collect();
        egui::Area::new(egui::Id::unique("autorunners-toasts"))
            .anchor(egui::Align2::RIGHT_TOP, [-12.0, 12.0])
            .show(ctx, |ui| {
                for (msg, err) in &toasts {
                    let color = if *err { RED } else { GREEN };
                    ui.group(|ui| {
                        ui.set_min_width(260.0);
                        ui.label(egui::RichText::new(msg).color(color));
                    });
                    ui.add_space(6.0);
                }
            });
    }

    fn render_confirm(&mut self, ctx: &egui::Context) {
        let Some(req) = self.confirm.clone() else {
            return;
        };
        let mut executed: Option<ConfirmAction> = None;
        let mut cancel = false;
        egui::Window::new(req.title.clone())
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_min_width(340.0);
                ui.label(&req.body);
                ui.add_space(8.0);
                ui.checkbox(&mut self.confirm_checked, "I understand — proceed");
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(self.confirm_checked, egui::Button::new("Confirm"))
                        .clicked()
                    {
                        executed = Some(req.action.clone());
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if let Some(a) = executed {
            self.confirm = None;
            self.confirm_checked = false;
            self.execute_confirm(a);
        } else if cancel || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.confirm = None;
            self.confirm_checked = false;
        }
    }

    fn chip(ui: &mut egui::Ui, label: &str, value: &str, color: egui::Color32) {
        ui.group(|ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(label).small().color(MUTED));
                ui.label(egui::RichText::new(value).strong().color(color));
            });
        });
    }

    fn kpi(ui: &mut egui::Ui, title: &str, value: &str, sub: Option<&str>, bar: Option<f32>) {
        ui.group(|ui| {
            ui.set_min_width(170.0);
            ui.label(
                egui::RichText::new(title.to_uppercase())
                    .small()
                    .color(MUTED),
            );
            ui.label(egui::RichText::new(value).strong().size(18.0));
            if let Some(b) = bar {
                ui.add(egui::ProgressBar::new(b).desired_width(160.0));
            }
            if let Some(s) = sub {
                ui.label(egui::RichText::new(s).small().color(MUTED));
            }
        });
    }

    fn sparkline(&self, ui: &mut egui::Ui) {
        ui.group(|ui| {
            ui.set_min_width(320.0);
            ui.label(
                egui::RichText::new("CPU HISTORY — RUNNER (THREADS) / HOST (%)")
                    .small()
                    .color(MUTED),
            );
            let h = 72.0;
            let w = ui.available_width().max(280.0);
            let (rect, _resp) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::hover());
            let painter = ui.painter_at(rect);
            painter.rect_filled(
                rect,
                egui::CornerRadius::same(4),
                ui.visuals().extreme_bg_color,
            );
            if self.cpu_hist.len() < 2 {
                painter.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "collecting…",
                    egui::FontId::proportional(13.0),
                    MUTED,
                );
                return;
            }
            let draw = |hist: &VecDeque<f64>, color: egui::Color32, scale: f32| {
                let n = hist.len();
                let pts: Vec<egui::Pos2> = hist
                    .iter()
                    .enumerate()
                    .map(|(i, v)| {
                        let x = rect.left() + (i as f32 / (n - 1) as f32) * rect.width();
                        let y = rect.bottom()
                            - ((*v as f32 / scale).clamp(0.0, 1.0) * (rect.height() - 8.0))
                            - 4.0;
                        egui::pos2(x, y)
                    })
                    .collect();
                for w in pts.windows(2) {
                    painter.line_segment([w[0], w[1]], egui::Stroke::new(2.0, color));
                }
            };
            let max_r = self.cpu_hist.iter().cloned().fold(1.0f64, f64::max) as f32;
            draw(&self.cpu_hist, ACCENT, max_r.max(1.0));
            draw(&self.host_hist, MUTED, 100.0);
        });
    }

    fn dashboard_page(&mut self, ui: &mut egui::Ui) {
        // Diagnostic strip: individual verdicts, not one boolean.
        let slots: Vec<Value> = self
            .status
            .as_ref()
            .and_then(|s| s["slots"].as_array().cloned())
            .unwrap_or_default();
        let healthy = slots
            .iter()
            .filter(|s| s["health"]["passed"].as_bool() == Some(true))
            .count();
        let problems = self
            .status
            .as_ref()
            .and_then(|s| s["config_problems"].as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        ui.horizontal_wrapped(|ui| {
            Self::chip(
                ui,
                "Token file",
                if self.token_ok { "OK" } else { "missing" },
                if self.token_ok { GREEN } else { AMBER },
            );
            Self::chip(
                ui,
                "Daemon",
                if self.reachable {
                    "reachable"
                } else {
                    "waiting"
                },
                if self.reachable { GREEN } else { AMBER },
            );
            let sup = self
                .status
                .as_ref()
                .map(|s| api::txt(&s["supervisor"]))
                .unwrap_or_default();
            Self::chip(
                ui,
                "Supervisor",
                if sup.is_empty() { "unknown" } else { &sup },
                if sup == "running" { GREEN } else { AMBER },
            );
            Self::chip(
                ui,
                "Slots healthy",
                &format!("{healthy}/{}", slots.len()),
                if healthy == slots.len() && !slots.is_empty() {
                    GREEN
                } else {
                    AMBER
                },
            );
            if problems > 0 {
                Self::chip(ui, "Config problems", &problems.to_string(), RED);
            }
        });
        if !self.reachable {
            ui.add_space(8.0);
            ui.group(|ui| {
                ui.label(
                    egui::RichText::new("Waiting for the supervisor to come up…")
                        .color(AMBER)
                        .strong(),
                );
                if let Some(e) = &self.last_error {
                    ui.label(egui::RichText::new(e).small().color(MUTED));
                }
            });
        }
        ui.add_space(10.0);
        let t = self
            .status
            .as_ref()
            .map(|s| s["telemetry"].clone())
            .unwrap_or_else(|| Value::Null);
        egui::Grid::new("kpi_grid")
            .spacing([8.0, 8.0])
            .num_columns(3)
            .show(ui, |ui| {
                let alloc = api::num(&t["threads_allocated"]);
                let budget = api::num(&t["thread_budget"]);
                Self::kpi(
                    ui,
                    "Threads allocated",
                    &format!("{} / {}", alloc as i64, budget as i64),
                    None,
                    Some(if budget > 0.0 {
                        (alloc / budget).clamp(0.0, 1.0) as f32
                    } else {
                        0.0
                    }),
                );
                Self::kpi(
                    ui,
                    "Runner CPU",
                    &format!("{:.2} threads", api::num(&t["runner_cpu_threads"])),
                    None,
                    None,
                );
                Self::kpi(
                    ui,
                    "Runner RAM",
                    &api::fmt_mb(api::num(&t["runner_mem_mb"])),
                    None,
                    None,
                );
                ui.end_row();
                Self::kpi(
                    ui,
                    "Host CPU",
                    &format!("{:.0}%", api::num(&t["host_cpu_percent"])),
                    Some(&format!("across {} host threads", t["host_threads"])),
                    None,
                );
                Self::kpi(
                    ui,
                    "Host RAM",
                    &format!(
                        "{} / {}",
                        api::fmt_mb(api::num(&t["host_mem_used_mb"])),
                        api::fmt_mb(api::num(&t["host_mem_total_mb"]))
                    ),
                    None,
                    None,
                );
                Self::kpi(
                    ui,
                    "WSL VM",
                    &format!(
                        "{} vCPU · {} free",
                        t["wsl_vm_cpus"],
                        api::fmt_mb(api::num(&t["wsl_vm_mem_avail_mb"]))
                    ),
                    Some(&format!(
                        "of {} total",
                        api::fmt_mb(api::num(&t["wsl_vm_mem_total_mb"]))
                    )),
                    None,
                );
                ui.end_row();
            });
        ui.add_space(8.0);
        self.sparkline(ui);
        ui.add_space(4.0);
        ui.label(egui::RichText::new("Runner slots").strong().size(16.0));
        egui::ScrollArea::horizontal()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Grid::new("slots_grid")
                    .striped(true)
                    .spacing([10.0, 6.0])
                    .num_columns(13)
                    .show(ui, |ui| {
                        for h in [
                            "Slot",
                            "Pool",
                            "Mode",
                            "State",
                            "Runner ID",
                            "CPUs",
                            "Threads now/min",
                            "Mem limit",
                            "Current job",
                            "Health",
                            "Jobs done",
                            "CPU",
                            "RAM",
                        ] {
                            ui.label(egui::RichText::new(h).strong().color(MUTED));
                        }
                        ui.end_row();
                        if slots.is_empty() {
                            ui.label(if self.status.is_none() {
                                "Loading…"
                            } else {
                                "No slots reported."
                            });
                            for _ in 0..12 {
                                ui.label("");
                            }
                            ui.end_row();
                        }
                        for s in &slots {
                            ui.label(egui::RichText::new(api::txt(&s["name"])).strong());
                            ui.label(api::txt(&s["pool"]));
                            let mode = api::txt(&s["mode"]);
                            badge(ui, &mode, mode_color(&mode));
                            let state = api::txt(&s["state"]);
                            badge(ui, &state, state_color(&state));
                            ui.label(
                                s["runner_id"]
                                    .as_u64()
                                    .map(|v| v.to_string())
                                    .unwrap_or_else(|| "—".into()),
                            );
                            ui.label(api::txt(&s["cpus"]));
                            ui.label(format!(
                                "{} / {}",
                                s["threads"],
                                if s["threads_min"].is_null() {
                                    &s["threads"]
                                } else {
                                    &s["threads_min"]
                                }
                            ));
                            ui.label(api::fmt_mb(api::num(&s["memory_limit_mb"])));
                            let job = if s["job"].is_null() {
                                "—".to_string()
                            } else {
                                api::txt(&s["job"]["name"])
                            };
                            ui.label(job);
                            if s["health"].is_null() {
                                ui.label("—");
                            } else if s["health"]["passed"].as_bool() == Some(true) {
                                badge(ui, "Pass", GREEN);
                            } else {
                                badge(ui, "Fail", RED);
                            }
                            ui.label(format!("{}", s["jobs_done"]));
                            ui.label(format!("{:.2} thr", api::num(&s["cpu_percent"]) / 100.0));
                            ui.label(api::fmt_mb(api::num(&s["memory_mb"])));
                            ui.end_row();
                        }
                    });
            });
        ui.add_space(12.0);
        ui.label(egui::RichText::new("sccache").strong().size(16.0));
        let sc = t["sccache"].as_array().cloned().unwrap_or_default();
        if sc.is_empty() {
            ui.label(egui::RichText::new("sccache: no stats yet.").color(MUTED));
        } else {
            ui.horizontal_wrapped(|ui| {
                for x in &sc {
                    ui.group(|ui| {
                        ui.set_min_width(240.0);
                        ui.label(egui::RichText::new(api::txt(&x["pool"])).strong());
                        ui.label(format!(
                            "requests {} · hits {} · miss {}",
                            x["requests"], x["hits"], x["misses"]
                        ));
                        let rate = api::num(&x["hit_rate"]) as f32;
                        ui.add(egui::ProgressBar::new(rate.clamp(0.0, 1.0)).desired_width(200.0));
                        ui.label(
                            egui::RichText::new(format!(
                                "hit rate {:.2}% · cache {}",
                                rate * 100.0,
                                api::fmt_mb(api::num(&x["cache_size_mb"]))
                            ))
                            .small()
                            .color(MUTED),
                        );
                    });
                }
            });
        }
    }
}

impl eframe::App for GuiApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll_messages();
        if self.settings.auto_refresh {
            if self.last_status.elapsed() >= Duration::from_secs(self.settings.refresh_secs.max(1))
            {
                self.fetch_status_now();
            }
            let secondary_iv = (self.settings.refresh_secs * 5).max(10);
            if self.last_secondary.elapsed() >= Duration::from_secs(secondary_iv) {
                self.fetch_secondary_now();
            }
        }
        // Persist window size (debounced) so the next launch restores it.
        if let Some(rect) = ui.ctx().input(|i| i.viewport().inner_rect) {
            let sz = [rect.width(), rect.height()];
            if self.settings.window_size != Some(sz)
                && self.last_window_save.elapsed() > Duration::from_secs(1)
            {
                self.settings.window_size = Some(sz);
                self.settings.save();
                self.last_window_save = Instant::now();
            }
        }
        self.shortcuts(ui.ctx());
        egui::Panel::left("nav").exact_size(196.0).show(ui, |ui| {
            self.render_nav(ui);
        });
        egui::Panel::top("topbar").show(ui, |ui| {
            self.render_topbar(ui);
        });
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    match self.page {
                        Page::Dashboard => self.dashboard_page(ui),
                        Page::Fleet => self.fleet_page(ui),
                        Page::Pools => self.pools_page(ui),
                        Page::Jobs => self.jobs_page(ui),
                        Page::Events => self.events_page(ui),
                        Page::Operations => self.operations_page(ui),
                        Page::Interfaces => self.interfaces_page(ui),
                        Page::Settings => self.settings_page(ui),
                        Page::Config => self.config_page(ui),
                    }
                    ui.add_space(14.0);
                });
        });
        self.render_toasts(ui.ctx());
        self.render_confirm(ui.ctx());
        ui.ctx().request_repaint_after(Duration::from_millis(200));
    }
}

fn main() -> eframe::Result<()> {
    let settings = Settings::load();
    let size = settings.window_size.unwrap_or([1280.0, 840.0]);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("AutoRunners")
            .with_inner_size(size)
            .with_min_inner_size([920.0, 640.0]),
        ..Default::default()
    };
    eframe::run_native(
        "AutoRunners",
        options,
        Box::new(|cc| Ok(Box::new(GuiApp::new(cc, Settings::load())))),
    )
}
