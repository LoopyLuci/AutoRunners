//! Minimal Win32 FFI: job objects (CPU affinity + memory cap + kill-on-close for each runner slot),
//! starting a process suspended so it is inside its job before it can spawn anything,
//! suspend/resume notifications, and a single-instance mutex.
#![allow(non_snake_case, non_camel_case_types, clippy::upper_case_acronyms)]
use std::ffi::c_void;
type HANDLE = *mut c_void;
type BOOL = i32;

#[repr(C)]
#[derive(Default)]
struct BasicLimit {
    per_proc_user: i64,
    per_job_user: i64,
    flags: u32,
    min_ws: usize,
    max_ws: usize,
    active_limit: u32,
    affinity: usize,
    priority: u32,
    sched: u32,
}
#[repr(C)]
#[derive(Default)]
struct IoCounters {
    a: u64,
    b: u64,
    c: u64,
    d: u64,
    e: u64,
    f: u64,
}
#[repr(C)]
#[derive(Default)]
struct ExtLimit {
    basic: BasicLimit,
    io: IoCounters,
    proc_mem: usize,
    job_mem: usize,
    peak_proc: usize,
    peak_job: usize,
}
#[repr(C)]
#[derive(Default)]
struct Accounting {
    user: i64,
    kernel: i64,
    p_user: i64,
    p_kernel: i64,
    faults: u32,
    total: u32,
    active: u32,
    terminated: u32,
}
#[repr(C)]
struct ThreadEntry {
    size: u32,
    usage: u32,
    tid: u32,
    owner: u32,
    base_pri: i32,
    delta_pri: i32,
    flags: u32,
}
#[repr(C)]
struct NotifyParams {
    callback: unsafe extern "system" fn(*mut c_void, u32, *mut c_void) -> u32,
    context: *mut c_void,
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateJobObjectW(sa: *mut c_void, name: *const u16) -> HANDLE;
    fn SetInformationJobObject(job: HANDLE, class: i32, info: *mut c_void, len: u32) -> BOOL;
    fn QueryInformationJobObject(
        job: HANDLE,
        class: i32,
        info: *mut c_void,
        len: u32,
        ret: *mut u32,
    ) -> BOOL;
    fn AssignProcessToJobObject(job: HANDLE, process: HANDLE) -> BOOL;
    fn TerminateJobObject(job: HANDLE, code: u32) -> BOOL;
    fn CloseHandle(h: HANDLE) -> BOOL;
    fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> HANDLE;
    fn Thread32First(snap: HANDLE, e: *mut ThreadEntry) -> BOOL;
    fn Thread32Next(snap: HANDLE, e: *mut ThreadEntry) -> BOOL;
    fn OpenThread(access: u32, inherit: BOOL, tid: u32) -> HANDLE;
    fn ResumeThread(h: HANDLE) -> u32;
    fn CreateMutexW(sa: *mut c_void, owner: BOOL, name: *const u16) -> HANDLE;
    fn GetLastError() -> u32;
    fn GetActiveProcessorCount(group: u16) -> u32;
    fn OpenProcess(access: u32, inherit: BOOL, pid: u32) -> HANDLE;
}
#[link(name = "powrprof")]
extern "system" {
    fn PowerRegisterSuspendResumeNotification(
        flags: u32,
        recipient: HANDLE,
        reg: *mut HANDLE,
    ) -> u32;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub const CREATE_SUSPENDED: u32 = 0x4;
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
const LIMIT_AFFINITY: u32 = 0x10;
const LIMIT_PRIORITY: u32 = 0x20;
const LIMIT_JOB_MEMORY: u32 = 0x200;
const LIMIT_KILL_ON_CLOSE: u32 = 0x2000;
const BELOW_NORMAL: u32 = 0x4000;

pub struct Job {
    h: HANDLE,
}
unsafe impl Send for Job {}
unsafe impl Sync for Job {}

impl Job {
    /// A job whose processes may only run on `affinity` CPUs, together use at most `memory_bytes`, run at
    /// below-normal priority (the desktop stays responsive) and all die when the job handle closes.
    pub fn new(name: &str, affinity: u64, memory_bytes: u64) -> anyhow::Result<Self> {
        unsafe {
            let n = wide(name);
            let h = CreateJobObjectW(std::ptr::null_mut(), n.as_ptr());
            if h.is_null() {
                anyhow::bail!("CreateJobObject failed ({})", GetLastError());
            }
            let mut e = ExtLimit::default();
            e.basic.flags =
                LIMIT_AFFINITY | LIMIT_PRIORITY | LIMIT_JOB_MEMORY | LIMIT_KILL_ON_CLOSE;
            e.basic.affinity = affinity as usize;
            e.basic.priority = BELOW_NORMAL;
            e.job_mem = memory_bytes as usize;
            if SetInformationJobObject(
                h,
                9,
                &mut e as *mut _ as *mut c_void,
                std::mem::size_of::<ExtLimit>() as u32,
            ) == 0
            {
                let err = GetLastError();
                CloseHandle(h);
                anyhow::bail!("SetInformationJobObject failed ({err})");
            }
            Ok(Self { h })
        }
    }
    pub fn assign_pid(&self, pid: u32) -> anyhow::Result<()> {
        unsafe {
            let p = OpenProcess(
                0x0001 | 0x0100 | 0x1000, /* TERMINATE | SET_QUOTA | QUERY_LIMITED */
                0,
                pid,
            );
            if p.is_null() {
                anyhow::bail!("OpenProcess({pid}) failed ({})", GetLastError());
            }
            let ok = AssignProcessToJobObject(self.h, p);
            let err = GetLastError();
            CloseHandle(p);
            if ok == 0 {
                anyhow::bail!("AssignProcessToJobObject failed ({err})");
            }
            Ok(())
        }
    }
    pub fn terminate(&self) {
        unsafe {
            TerminateJobObject(self.h, 1);
        }
    }
    /// (total CPU time in 100 ns units, active process count)
    pub fn accounting(&self) -> (i64, u32) {
        unsafe {
            let mut a = Accounting::default();
            if QueryInformationJobObject(
                self.h,
                1,
                &mut a as *mut _ as *mut c_void,
                std::mem::size_of::<Accounting>() as u32,
                std::ptr::null_mut(),
            ) == 0
            {
                return (0, 0);
            }
            (a.user + a.kernel, a.active)
        }
    }
    /// The limits Windows actually has on the job (read back, for verification).
    pub fn limits(&self) -> (u64, u64, u32) {
        unsafe {
            let mut e = ExtLimit::default();
            QueryInformationJobObject(
                self.h,
                9,
                &mut e as *mut _ as *mut c_void,
                std::mem::size_of::<ExtLimit>() as u32,
                std::ptr::null_mut(),
            );
            (e.basic.affinity as u64, e.job_mem as u64, e.basic.flags)
        }
    }
    pub fn pids(&self) -> Vec<u32> {
        unsafe {
            let mut buf = vec![0usize; 2 + 2048];
            if QueryInformationJobObject(
                self.h,
                3,
                buf.as_mut_ptr() as *mut c_void,
                (buf.len() * std::mem::size_of::<usize>()) as u32,
                std::ptr::null_mut(),
            ) == 0
            {
                return vec![];
            }
            let n = (buf[0] >> 32) as usize; // NumberOfProcessIdsInList is the 2nd u32 in the first 8 bytes
            buf[1..1 + n.min(2048)].iter().map(|p| *p as u32).collect()
        }
    }
}
impl Drop for Job {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.h);
        }
    }
}

/// Resume every thread of a process started with CREATE_SUSPENDED (after it was put in its job).
pub fn resume_process(pid: u32) -> anyhow::Result<()> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(0x4, 0);
        if snap as isize == -1 {
            anyhow::bail!("toolhelp snapshot failed");
        }
        let mut e = ThreadEntry {
            size: std::mem::size_of::<ThreadEntry>() as u32,
            usage: 0,
            tid: 0,
            owner: 0,
            base_pri: 0,
            delta_pri: 0,
            flags: 0,
        };
        let mut n = 0;
        if Thread32First(snap, &mut e) != 0 {
            loop {
                if e.owner == pid {
                    let t = OpenThread(0x2, 0, e.tid);
                    if !t.is_null() {
                        ResumeThread(t);
                        CloseHandle(t);
                        n += 1;
                    }
                }
                if Thread32Next(snap, &mut e) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        if n == 0 {
            anyhow::bail!("no threads found for pid {pid}");
        }
        Ok(())
    }
}

pub fn logical_cpus() -> u32 {
    unsafe { GetActiveProcessorCount(0xFFFF) }
}

/// Returns false if another instance already holds the mutex.
pub fn single_instance(name: &str) -> bool {
    unsafe {
        let n = wide(name);
        let h = CreateMutexW(std::ptr::null_mut(), 1, n.as_ptr());
        !h.is_null() && GetLastError() != 183
    }
}

pub type PowerCb = Box<dyn Fn(u32) + Send + Sync>;
static mut POWER_CB: Option<PowerCb> = None;
unsafe extern "system" fn power_cb(_ctx: *mut c_void, kind: u32, _setting: *mut c_void) -> u32 {
    #[allow(static_mut_refs)]
    if let Some(cb) = POWER_CB.as_ref() {
        cb(kind);
    }
    0
}
pub const PBT_APMSUSPEND: u32 = 0x4;
pub const PBT_APMRESUMESUSPEND: u32 = 0x7;
pub const PBT_APMRESUMEAUTOMATIC: u32 = 0x12;

/// Registers for suspend/resume notifications (works for a normal user process, no window needed).
pub fn register_power(cb: PowerCb) -> anyhow::Result<()> {
    unsafe {
        POWER_CB = Some(cb);
        let params = Box::leak(Box::new(NotifyParams {
            callback: power_cb,
            context: std::ptr::null_mut(),
        }));
        let mut reg: HANDLE = std::ptr::null_mut();
        let r = PowerRegisterSuspendResumeNotification(
            2, /* DEVICE_NOTIFY_CALLBACK */
            params as *mut _ as HANDLE,
            &mut reg,
        );
        if r != 0 {
            anyhow::bail!("PowerRegisterSuspendResumeNotification failed ({r})");
        }
        Ok(())
    }
}
