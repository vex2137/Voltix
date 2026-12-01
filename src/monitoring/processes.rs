//! Linux process sampling and lifecycle actions. PID + start ticks identify a process lifetime.
use serde::Serialize;

pub const PROCESS_LIMIT: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessActionError {
    InvalidTarget,
    NotFound,
    PermissionDenied,
    Unsupported,
    Failed(i32),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize)]
pub struct ProcessKey {
    pub pid: u32,
    pub start_ticks: u64,
}
impl ProcessKey {
    pub fn encode(self) -> String {
        format!("{}:{}", self.pid, self.start_ticks)
    }
    pub fn decode(value: &str) -> Option<Self> {
        let (pid, start) = value.split_once(':')?;
        let pid = pid.parse().ok()?;
        (pid != 0).then_some(Self {
            pid,
            start_ticks: start.parse().ok()?,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Process {
    pub pid: u32,
    pub start_ticks: u64,
    pub name: String,
    pub cpu_percent: Option<f64>,
    pub memory: u64,
    pub ppid: u32,
    pub uid: Option<u32>,
    pub user: String,
    pub state: char,
    pub threads: Option<u64>,
    pub nice: Option<i32>,
}
impl Process {
    pub fn key(&self) -> ProcessKey {
        ProcessKey {
            pid: self.pid,
            start_ticks: self.start_ticks,
        }
    }
}

pub fn is_kernel_thread(p: &Process) -> bool {
    p.pid == 2 || p.ppid == 2
}

#[derive(Clone, Debug, Serialize)]
pub struct ProcessDetails {
    pub process: Process,
    pub executable: Option<String>,
    pub command: Option<String>,
    pub command_truncated: bool,
}

pub fn parse_process(pid: u32, stat: &str, page_size: u64) -> Option<(Process, u64, u64)> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let name = stat.get(open + 1..close)?;
    let mut fields = stat.get(close + 1..)?.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let ppid = fields.next()?.parse().ok()?;
    let user_ticks = fields.nth(9)?.parse::<u64>().ok()?; // field 14
    let ticks = user_ticks.checked_add(fields.next()?.parse().ok()?)?; // field 15
    let nice = fields.nth(3)?.parse::<i32>().ok()?; // field 19
    let threads = fields.next()?.parse().ok()?; // field 20
    let start = fields.nth(1)?.parse().ok()?; // field 22
    let rss = fields.nth(1)?.parse::<u64>().ok()?; // field 24
    Some((
        Process {
            pid,
            start_ticks: start,
            name: name
                .chars()
                .map(|c| if c.is_control() { '�' } else { c })
                .collect(),
            cpu_percent: None,
            memory: rss.checked_mul(page_size)?,
            ppid,
            state,
            threads: Some(threads),
            nice: Some(nice),
            ..Process::default()
        },
        ticks,
        start,
    ))
}

/// Read the effective UID, rather than proc directory ownership (which can be
/// root for non-dumpable processes owned by another user).
pub fn parse_effective_uid(status: &str) -> Option<u32> {
    status.lines().find_map(|line| {
        line.strip_prefix("Uid:")?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    })
}

/// Parse total system jiffies (first 8 fields: user..=steal) and logical CPU count from `/proc/stat`.
pub fn parse_proc_stat_totals(stat: &str) -> Option<(u64, usize)> {
    let mut total_ticks = None;
    let mut logical_cpus = 0usize;
    for line in stat.lines() {
        let mut parts = line.split_whitespace();
        let Some(label) = parts.next() else {
            continue;
        };
        if label == "cpu" {
            let mut sum = 0u64;
            let mut count = 0usize;
            for field in parts.take(8) {
                sum = sum.checked_add(field.parse::<u64>().ok()?)?;
                count += 1;
            }
            if count >= 4 {
                total_ticks = Some(sum);
            }
        } else if let Some(rest) = label.strip_prefix("cpu") {
            if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                logical_cpus += 1;
            }
        }
    }
    total_ticks.map(|t| (t, logical_cpus))
}

/// Compute per-process CPU% relative to total system jiffies scaled by logical cores
/// so 1 full core equals 100.0% (matching `htop` and standard Linux monitors).
pub fn cpu_percent_from_system_ticks(
    prev_proc_ticks: u64,
    curr_proc_ticks: u64,
    prev_total_ticks: u64,
    curr_total_ticks: u64,
    num_logical_cpus: usize,
) -> Option<f64> {
    if num_logical_cpus == 0 {
        return None;
    }
    let total_delta = curr_total_ticks.checked_sub(prev_total_ticks)?;
    if total_delta == 0 {
        return None;
    }
    let proc_delta = curr_proc_ticks.checked_sub(prev_proc_ticks)?;
    Some((proc_delta as f64 / total_delta as f64) * num_logical_cpus as f64 * 100.0)
}

/// Linux process CPU is a percentage of one logical core, and may exceed 100%.
pub fn cpu_delta(previous: u64, current: u64, seconds: f64, ticks_per_second: u64) -> Option<f64> {
    if ticks_per_second == 0 {
        return None;
    }
    super::extended::rate(previous, current, seconds).map(|n| n * 100. / ticks_per_second as f64)
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::{
        collections::HashMap,
        fs,
        io::Read,
        path::Path,
        sync::Arc,
        time::{Duration, Instant},
    };

    #[derive(Default)]
    pub struct ProcessMonitor {
        previous: HashMap<u32, u64>,
        previous_start: HashMap<u32, u64>,
        previous_total_ticks: Option<u64>,
        at: Option<Instant>,
        has_delta: bool,
        users: HashMap<u32, String>,
        users_at: Option<Instant>,
        generation: u64,
    }
    pub struct ProcessSample {
        pub rows: Arc<Vec<Process>>,
        pub count: Option<u64>,
        pub threads: Option<u64>,
        pub current_uid: u32,
        pub available: bool,
        pub generation: u64,
        pub truncated: bool,
        pub details: Option<ProcessDetails>,
    }
    impl ProcessMonitor {
        pub fn has_delta(&self) -> bool {
            self.has_delta
        }
        pub fn reset(&mut self) {
            self.previous.clear();
            self.previous_start.clear();
            self.previous_total_ticks = None;
            self.at = None;
            self.has_delta = false;
        }
        pub fn sample(&mut self, now: Instant, selected: Option<ProcessKey>) -> ProcessSample {
            self.generation = self.generation.wrapping_add(1);
            if self
                .users_at
                .is_none_or(|at| now.duration_since(at) >= Duration::from_secs(60))
            {
                self.users = fs::read_to_string("/etc/passwd")
                    .unwrap_or_default()
                    .lines()
                    .filter_map(|s| {
                        let mut f = s.split(':');
                        let name = f.next()?;
                        f.next()?;
                        Some((f.next()?.parse().ok()?, name.to_owned()))
                    })
                    .collect();
                self.users_at = Some(now);
            }
            let prev_total_ticks = self.previous_total_ticks;
            let stat_totals = fs::read_to_string("/proc/stat")
                .ok()
                .and_then(|s| parse_proc_stat_totals(&s));
            let curr_total_ticks = stat_totals.map(|(t, _)| t);
            let num_logical_cpus = stat_totals
                .map(|(_, c)| c)
                .filter(|&c| c > 0)
                .unwrap_or_else(|| {
                    unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }.max(1) as usize
                });
            let dt = self.at.map(|at| now.duration_since(at).as_secs_f64());
            let had_prev = self.at.is_some();
            self.at = Some(now);
            let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
            let pages = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            let entries = fs::read_dir("/proc");
            let available = entries.is_ok() && ticks > 0 && pages > 0;
            let mut rows = Vec::with_capacity(self.previous.len());
            let mut count = 0;
            let mut attempted = 0;
            let mut next = HashMap::with_capacity(self.previous.len());
            let mut next_start = HashMap::with_capacity(self.previous_start.len());
            for entry in entries.into_iter().flatten().filter_map(Result::ok) {
                let Some(pid) = entry
                    .file_name()
                    .to_str()
                    .and_then(|s| s.parse::<u32>().ok())
                else {
                    continue;
                };
                count += 1;
                if !available || attempted >= PROCESS_LIMIT {
                    continue;
                }
                attempted += 1;
                let path = entry.path();
                let Some((mut p, current, start)) = fs::read_to_string(path.join("stat"))
                    .ok()
                    .and_then(|s| parse_process(pid, &s, pages as u64))
                else {
                    continue;
                };
                p.uid = fs::read_to_string(path.join("status"))
                    .ok()
                    .and_then(|s| parse_effective_uid(&s));
                p.user = self.user(p.uid);
                let same_lifetime = self.previous_start.get(&pid).copied() == Some(start);
                p.cpu_percent = if same_lifetime {
                    self.previous.get(&pid).and_then(|&old| {
                        prev_total_ticks
                            .zip(curr_total_ticks)
                            .and_then(|(prev_tot, curr_tot)| {
                                cpu_percent_from_system_ticks(
                                    old,
                                    current,
                                    prev_tot,
                                    curr_tot,
                                    num_logical_cpus,
                                )
                            })
                            .or_else(|| dt.and_then(|dt| cpu_delta(old, current, dt, ticks as u64)))
                    })
                } else {
                    None
                };
                next.insert(pid, current);
                next_start.insert(pid, start);
                rows.push(p);
            }
            self.previous = next;
            self.previous_start = next_start;
            self.previous_total_ticks = curr_total_ticks;
            self.has_delta = had_prev;
            // /proc/loadavg reports all existing kernel scheduling entities (threads).
            let threads = fs::read_to_string("/proc/loadavg")
                .ok()
                .and_then(|s| s.split_whitespace().nth(3)?.split_once('/')?.1.parse().ok());
            let details = selected.and_then(|key| self.details(key, pages.max(1) as u64, &rows));
            ProcessSample {
                rows: Arc::new(rows),
                count: available.then_some(count),
                threads,
                current_uid: unsafe { libc::geteuid() },
                available,
                generation: self.generation,
                truncated: count > PROCESS_LIMIT as u64,
                details,
            }
        }
        fn user(&self, uid: Option<u32>) -> String {
            uid.map(|uid| {
                self.users
                    .get(&uid)
                    .cloned()
                    .unwrap_or_else(|| uid.to_string())
            })
            .unwrap_or_default()
        }
        fn details(&self, key: ProcessKey, pages: u64, rows: &[Process]) -> Option<ProcessDetails> {
            let root = std::path::PathBuf::from(format!("/proc/{}", key.pid));
            let mut p = read_key(&root, pages, key)?;
            p.uid = fs::read_to_string(root.join("status"))
                .ok()
                .and_then(|s| parse_effective_uid(&s));
            p.user = self.user(p.uid);
            if let Some(sample) = rows.iter().find(|p| p.key() == key) {
                p.cpu_percent = sample.cpu_percent;
            }
            let executable = fs::read_link(root.join("exe"))
                .ok()
                .map(|p| p.to_string_lossy().into_owned());
            let mut bytes = Vec::new();
            let command = fs::File::open(root.join("cmdline")).ok().and_then(|f| {
                f.take(16_385).read_to_end(&mut bytes).ok()?;
                Some(
                    String::from_utf8_lossy(&bytes[..bytes.len().min(16_384)])
                        .split('\0')
                        .filter(|s| !s.is_empty())
                        .map(|s| format!("{s:?}"))
                        .collect::<Vec<_>>()
                        .join(" "),
                )
            });
            // A recycled PID must never receive details or CPU from a different lifetime.
            read_key(&root, pages, key)?;
            Some(ProcessDetails {
                process: p,
                executable,
                command,
                command_truncated: bytes.len() > 16_384,
            })
        }
    }
    fn read_key(root: &Path, pages: u64, key: ProcessKey) -> Option<Process> {
        let p = parse_process(key.pid, &fs::read_to_string(root.join("stat")).ok()?, pages)?.0;
        (p.key() == key).then_some(p)
    }

    fn verify_lifetime(key: ProcessKey) -> Result<(), ProcessActionError> {
        if key.pid == 0 {
            return Err(ProcessActionError::InvalidTarget);
        }
        let pages = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1) as u64;
        let root = std::path::PathBuf::from(format!("/proc/{}", key.pid));
        read_key(&root, pages, key)
            .map(|_| ())
            .ok_or(ProcessActionError::NotFound)
    }

    fn map_errno() -> ProcessActionError {
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::EPERM | libc::EACCES) => ProcessActionError::PermissionDenied,
            Some(libc::ESRCH) => ProcessActionError::NotFound,
            Some(code) => ProcessActionError::Failed(code),
            None => ProcessActionError::Failed(0),
        }
    }

    pub fn send_signal(key: ProcessKey, signal: libc::c_int) -> Result<(), ProcessActionError> {
        verify_lifetime(key)?;
        let rc = unsafe { libc::kill(key.pid as libc::pid_t, signal) };
        if rc == 0 {
            Ok(())
        } else {
            Err(map_errno())
        }
    }

    pub fn set_priority(key: ProcessKey, nice: i32) -> Result<(), ProcessActionError> {
        if !(-20..=19).contains(&nice) {
            return Err(ProcessActionError::InvalidTarget);
        }
        verify_lifetime(key)?;
        let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, key.pid as libc::id_t, nice) };
        if rc == 0 {
            Ok(())
        } else {
            Err(map_errno())
        }
    }
}
#[cfg(target_os = "linux")]
pub use linux::ProcessMonitor;

pub fn terminate_process(key: ProcessKey) -> Result<(), ProcessActionError> {
    #[cfg(target_os = "linux")]
    {
        linux::send_signal(key, libc::SIGTERM)
    }
    #[cfg(target_os = "windows")]
    {
        use crate::platform::ProcessCollector;
        crate::platform::windows::WindowsProcessCollector::default().terminate(key)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = key;
        Err(ProcessActionError::Unsupported)
    }
}

pub fn kill_process(key: ProcessKey) -> Result<(), ProcessActionError> {
    #[cfg(target_os = "linux")]
    {
        linux::send_signal(key, libc::SIGKILL)
    }
    #[cfg(target_os = "windows")]
    {
        use crate::platform::ProcessCollector;
        crate::platform::windows::WindowsProcessCollector::default().kill(key)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = key;
        Err(ProcessActionError::Unsupported)
    }
}

pub fn set_process_nice(key: ProcessKey, nice: i32) -> Result<(), ProcessActionError> {
    #[cfg(target_os = "linux")]
    {
        linux::set_priority(key, nice)
    }
    #[cfg(target_os = "windows")]
    {
        use crate::platform::ProcessCollector;
        crate::platform::windows::WindowsProcessCollector::default().set_nice(key, nice)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = (key, nice);
        Err(ProcessActionError::Unsupported)
    }
}
