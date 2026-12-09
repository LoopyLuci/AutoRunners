//! Shared data model: what the supervisor reports and every interface (REST, CLI, MCP, A2A, ACP, GUI) shows.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SlotState {
    Stopped,
    Paused,
    Preparing,
    HealthCheck,
    Registering,
    /// Registered and listening for a job.
    Idle,
    Busy,
    /// Failed its health check or kept failing for infrastructure reasons: takes no jobs.
    Quarantined,
    /// Waiting before a retry after an error.
    Backoff,
    /// The PC is going to sleep / just woke up.
    Suspended,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CheckResult {
    pub status: String,
    pub name: String,
    pub detail: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct HealthReport {
    pub at: DateTime<Utc>,
    pub full: bool,
    pub passed: bool,
    pub checks: Vec<CheckResult>,
    pub duration_ms: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct CurrentJob {
    pub name: String,
    pub started: Option<DateTime<Utc>>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SlotStatus {
    pub name: String,
    pub pool: String,
    pub repo: String,
    pub platform: String,
    pub mode: String,
    pub n: u32,
    pub state: SlotState,
    pub detail: String,
    /// The CPUs the slot may use right now (dynamic allocation changes this while it runs).
    pub cpus: String,
    /// Threads the slot has right now (the size of `cpus`).
    pub threads: u32,
    /// Threads the slot is guaranteed (the pool's `threads_per_runner`).
    #[serde(default)]
    pub threads_min: u32,
    pub memory_limit_mb: u64,
    pub runner_id: Option<u64>,
    pub job: Option<CurrentJob>,
    pub health: Option<HealthReport>,
    pub jobs_done: u64,
    pub infra_failures_in_row: u32,
    pub cpu_percent: f64,
    pub memory_mb: f64,
    pub since: DateTime<Utc>,
    /// Limits the OS actually enforces right now, read back from Windows (job object) or Linux (cgroup + affinity).
    #[serde(default)]
    pub enforced: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Event {
    pub id: u64,
    pub at: DateTime<Utc>,
    /// lifecycle | health | job | recovery | power | config | interface | error
    pub kind: String,
    pub level: String,
    pub slot: Option<String>,
    pub message: String,
    #[serde(default)]
    pub data: serde_json::Value,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct JobRecord {
    pub slot: String,
    pub repo: String,
    pub name: String,
    pub started: DateTime<Utc>,
    pub finished: Option<DateTime<Utc>>,
    /// Succeeded | Failed | Canceled | Killed (by supervisor) | Lost
    pub result: String,
    pub duration_s: Option<f64>,
    #[serde(default)]
    pub run_id: Option<u64>,
    #[serde(default)]
    pub job_id: Option<u64>,
    #[serde(default)]
    pub verdict: Option<String>,
    #[serde(default)]
    pub rerun: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct SccacheStats {
    pub pool: String,
    pub requests: u64,
    pub hits: u64,
    pub misses: u64,
    pub hit_rate: f64,
    pub cache_size_mb: f64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Telemetry {
    pub at: Option<DateTime<Utc>>,
    pub host_cpu_percent: f64,
    pub host_threads: u32,
    pub host_mem_used_mb: f64,
    pub host_mem_total_mb: f64,
    /// Distinct CPUs AutoRunners slots are allowed to use (union of the CPU sets of running slots; never above the budget).
    pub threads_allocated: u32,
    pub thread_budget: u32,
    /// CPU used by runner slots, in threads-worth (100% of one thread = 1.0).
    pub runner_cpu_threads: f64,
    pub runner_mem_mb: f64,
    pub memory_budget_mb: u64,
    pub wsl_vm_cpus: u32,
    pub wsl_vm_mem_total_mb: f64,
    pub wsl_vm_mem_avail_mb: f64,
    pub sccache: Vec<SccacheStats>,
    /// `dynamic` or `static` (`[allocation] mode`).
    #[serde(default)]
    pub allocation_mode: String,
    /// Per slot: threads now against the reserved minimum.
    #[serde(default)]
    pub slot_threads: Vec<SlotThreads>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct SlotThreads {
    pub slot: String,
    pub pool: String,
    pub threads: u32,
    pub threads_min: u32,
    pub busy: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct InterfaceStatus {
    pub id: String,
    pub title: String,
    pub enabled: bool,
    pub transport: String,
    pub endpoint: String,
    pub auth: String,
    pub spec: String,
    pub notes: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Status {
    pub version: String,
    pub host: String,
    pub started: DateTime<Utc>,
    /// running | paused | stopped | suspended
    pub supervisor: String,
    pub slots: Vec<SlotStatus>,
    pub telemetry: Telemetry,
    pub config_problems: Vec<String>,
    pub pending_reruns: Vec<serde_json::Value>,
    pub last_power_event: Option<Event>,
    #[serde(default)]
    pub fabric: FabricStatus,
    /// The other hosts this daemon watches (`[[remote]]`); empty on a single-host install.
    #[serde(default)]
    pub remotes: Vec<RemoteBrief>,
}

/// One remote host as the last poll saw it. An unreachable remote keeps its last-known numbers (`stale`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct RemoteBrief {
    pub name: String,
    pub enabled: bool,
    pub reachable: bool,
    /// How the daemon is reached: `ssh` (tunnel kept by this daemon), `external` (something else listens on the local
    /// port), `down: ...`, or `direct` (no ssh set).
    pub link: String,
    pub last_ok: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub supervisor: String,
    pub slots_total: u32,
    pub slots_busy: u32,
    pub slots_idle: u32,
    pub threads_allocated: u32,
    pub thread_budget: u32,
}

/// Where the optional ComputeFabric registration stands.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct FabricStatus {
    pub enabled: bool,
    pub url: String,
    pub token_file: String,
    /// The `autorunners` service exists on the node.
    pub registered: bool,
    /// The service's id on the node.
    pub service_id: Option<String>,
    /// The service's state as the node reports it (running, stopped, ...).
    pub service_state: Option<String>,
    /// The node answered the last call.
    pub reachable: bool,
    pub last_ok: Option<DateTime<Utc>>,
    pub last_checked: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}
