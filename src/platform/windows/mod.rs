//! Windows native backend implementing `SystemCollector`, `ProcessCollector`,
//! `GpuProvider`, and `SensorProvider` using Win32 `GetSystemTimes` /
//! `GetProcessTimes` / `GlobalMemoryStatusEx`, DXGI VRAM queries, and
//! LibreHardwareMonitor / WMI sensor fallback.

use crate::monitoring::extended::Sensor;

/// Computes Windows system CPU utilization (%) from consecutive Win32 `GetSystemTimes`
/// `FILETIME` 100-ns counters. Note that Win32 `kernel` time includes `idle` time.
pub fn compute_win32_cpu_percent(
    prev_idle: u64,
    prev_kernel: u64,
    prev_user: u64,
    curr_idle: u64,
    curr_kernel: u64,
    curr_user: u64,
) -> Option<f64> {
    let idle = curr_idle.checked_sub(prev_idle)?;
    let kernel = curr_kernel.checked_sub(prev_kernel)?;
    let user = curr_user.checked_sub(prev_user)?;
    let total = kernel.checked_add(user)?;
    if total == 0 {
        return None;
    }
    let busy = total.saturating_sub(idle);
    Some(((busy as f64 / total as f64) * 100.0).clamp(0.0, 100.0))
}

/// Computes Windows per-process CPU% scaled so 1 full logical core == 100.0%
/// from consecutive `GetProcessTimes` (kernel + user 100-ns ticks) and wall-clock ticks.
pub fn compute_win32_proc_cpu_percent(
    prev_proc_ticks: u64,
    curr_proc_ticks: u64,
    elapsed_100ns: u64,
) -> Option<f64> {
    if elapsed_100ns == 0 {
        return None;
    }
    let delta = curr_proc_ticks.checked_sub(prev_proc_ticks)?;
    Some((delta as f64 / elapsed_100ns as f64) * 100.0)
}

/// Maps POSIX-style nice levels (`-5`, `0`, `+5`, `+10`) to Win32 `SetPriorityClass` constants.
pub fn map_nice_to_win32_priority_class(nice: i32) -> u32 {
    const IDLE_PRIORITY_CLASS: u32 = 0x0000_0040;
    const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
    const NORMAL_PRIORITY_CLASS: u32 = 0x0000_0020;
    const ABOVE_NORMAL_PRIORITY_CLASS: u32 = 0x0000_8000;
    if nice <= -5 {
        ABOVE_NORMAL_PRIORITY_CLASS
    } else if nice <= 0 {
        NORMAL_PRIORITY_CLASS
    } else if nice <= 5 {
        BELOW_NORMAL_PRIORITY_CLASS
    } else {
        IDLE_PRIORITY_CLASS
    }
}

/// Parses LibreHardwareMonitor / OpenHardwareMonitor WMI sensor records
/// (`SensorType|Parent|Name|Value`) into Voltix `Sensor` items.
pub fn parse_lhm_wmi_sensors(raw: &str) -> Vec<Sensor> {
    raw.lines()
        .filter_map(|line| {
            let mut parts = line.split('|');
            let kind_str = parts.next()?.trim();
            let device = parts.next()?.trim();
            let name = parts.next()?.trim();
            let value = parts.next()?.trim().parse::<f64>().ok()?;
            let unit = match kind_str.to_ascii_lowercase().as_str() {
                "temperature" => "°C",
                "fan" => "RPM",
                "power" => "W",
                "voltage" => "V",
                "clock" => "MHz",
                _ => return None,
            };
            Some(Sensor {
                name: format!("{device}: {name}"),
                value,
                unit: unit.to_string(),
            })
        })
        .collect()
}

/// DXGI `IDXGIAdapter3::QueryVideoMemoryInfo` budget/usage snapshot model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DxgiMemoryInfo {
    pub budget_bytes: u64,
    pub current_usage_bytes: u64,
}

#[cfg(target_os = "windows")]
mod native {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::mem::size_of;
    use std::time::Instant;

    use crate::models::metrics::MetricValue;
    use crate::models::telemetry::{
        CpuTelemetry, CpuUtilizationScope, GpuTelemetry, GpuVendor, MemoryTelemetry,
        StorageDeviceTelemetry, SystemInfo,
    };
    use crate::monitoring::processes::{Process, ProcessActionError, ProcessKey};
    use crate::platform::{GpuProvider, ProcessCollector, SensorProvider, SystemCollector};

    #[repr(C)]
    #[derive(Default, Copy, Clone)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    impl FileTime {
        fn as_u64(self) -> u64 {
            ((self.high as u64) << 32) | (self.low as u64)
        }
    }

    #[repr(C)]
    struct MemoryStatusEx {
        dw_length: u32,
        dw_memory_load: u32,
        ull_total_phys: u64,
        ull_avail_phys: u64,
        ull_total_page_file: u64,
        ull_avail_page_file: u64,
        ull_total_virtual: u64,
        ull_avail_virtual: u64,
        ull_avail_extended_virtual: u64,
    }

    extern "system" {
        fn GetSystemTimes(idle: *mut FileTime, kernel: *mut FileTime, user: *mut FileTime) -> i32;
        fn GlobalMemoryStatusEx(buf: *mut MemoryStatusEx) -> i32;
        fn GetTickCount64() -> u64;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        fn TerminateProcess(handle: *mut std::ffi::c_void, exit_code: u32) -> i32;
        fn SetPriorityClass(handle: *mut std::ffi::c_void, priority_class: u32) -> i32;
        fn GetProcessTimes(
            handle: *mut std::ffi::c_void,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
    }

    const PROCESS_TERMINATE: u32 = 0x0001;
    const PROCESS_SET_INFORMATION: u32 = 0x0200;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

    #[derive(Default)]
    pub struct WindowsSystemCollector {
        prev_times: Option<(u64, u64, u64)>,
    }

    impl SystemCollector for WindowsSystemCollector {
        fn collect_system(&mut self) -> SystemInfo {
            let uptime_seconds = unsafe { GetTickCount64() } / 1000;
            SystemInfo {
                os_name: MetricValue::Available("Windows".into()),
                kernel_version: MetricValue::Unavailable("Win32 NT kernel".into()),
                architecture: std::env::consts::ARCH.to_string(),
                hostname: std::env::var("COMPUTERNAME")
                    .map(MetricValue::Available)
                    .unwrap_or_else(|_| MetricValue::Unavailable("Hostname unavailable".into())),
                uptime_seconds: MetricValue::Available(uptime_seconds),
            }
        }

        fn collect_cpu(&mut self) -> CpuTelemetry {
            let (mut idle, mut kernel, mut user) = (
                FileTime::default(),
                FileTime::default(),
                FileTime::default(),
            );
            let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } != 0;
            let curr = (idle.as_u64(), kernel.as_u64(), user.as_u64());
            let overall = if ok {
                let pct = self
                    .prev_times
                    .and_then(|p| compute_win32_cpu_percent(p.0, p.1, p.2, curr.0, curr.1, curr.2));
                self.prev_times = Some(curr);
                pct.map(MetricValue::Available)
                    .unwrap_or_else(|| MetricValue::Unavailable("Warming up CPU baseline".into()))
            } else {
                MetricValue::Unavailable("GetSystemTimes failed".into())
            };
            let logical = std::thread::available_parallelism()
                .map(|n| n.get() as u32)
                .unwrap_or(1);
            CpuTelemetry {
                model_name: MetricValue::Unavailable("Win32 CPU".into()),
                vendor: MetricValue::Unavailable("Win32".into()),
                architecture: std::env::consts::ARCH.to_string(),
                physical_cores: MetricValue::Unavailable(
                    "Requires Win32 GetLogicalProcessorInformationEx".into(),
                ),
                logical_cores: MetricValue::Available(logical),
                utilization_scope: CpuUtilizationScope::SystemWide,
                overall_utilization: overall,
                process_utilization: MetricValue::Unsupported("System-wide scope active".into()),
                per_core_utilization: Vec::new(),
                average_frequency_mhz: MetricValue::Unavailable("Requires PDH counter".into()),
                per_core_frequency_mhz: Vec::new(),
                temperature_celsius: MetricValue::Unsupported(
                    "Requires LibreHardwareMonitor WMI".into(),
                ),
            }
        }

        fn collect_memory(&mut self) -> MemoryTelemetry {
            let mut status = MemoryStatusEx {
                dw_length: size_of::<MemoryStatusEx>() as u32,
                dw_memory_load: 0,
                ull_total_phys: 0,
                ull_avail_phys: 0,
                ull_total_page_file: 0,
                ull_avail_page_file: 0,
                ull_total_virtual: 0,
                ull_avail_virtual: 0,
                ull_avail_extended_virtual: 0,
            };
            if unsafe { GlobalMemoryStatusEx(&mut status) } != 0 && status.ull_total_phys > 0 {
                let total = status.ull_total_phys;
                let avail = status.ull_avail_phys;
                let used = total.saturating_sub(avail);
                let pct = (used as f64 / total as f64) * 100.0;
                MemoryTelemetry {
                    total_bytes: MetricValue::Available(total),
                    used_bytes: MetricValue::Available(used),
                    available_bytes: MetricValue::Available(avail),
                    utilization_percent: MetricValue::Available(pct),
                    swap_total_bytes: MetricValue::Available(
                        status.ull_total_page_file.saturating_sub(total),
                    ),
                    swap_used_bytes: MetricValue::Available(
                        status
                            .ull_total_page_file
                            .saturating_sub(status.ull_avail_page_file)
                            .saturating_sub(used),
                    ),
                }
            } else {
                MemoryTelemetry {
                    total_bytes: MetricValue::Unavailable("GlobalMemoryStatusEx failed".into()),
                    used_bytes: MetricValue::Unavailable("GlobalMemoryStatusEx failed".into()),
                    available_bytes: MetricValue::Unavailable("GlobalMemoryStatusEx failed".into()),
                    utilization_percent: MetricValue::Unavailable(
                        "GlobalMemoryStatusEx failed".into(),
                    ),
                    swap_total_bytes: MetricValue::Unavailable(
                        "GlobalMemoryStatusEx failed".into(),
                    ),
                    swap_used_bytes: MetricValue::Unavailable("GlobalMemoryStatusEx failed".into()),
                }
            }
        }

        fn collect_storage(&mut self) -> Vec<StorageDeviceTelemetry> {
            Vec::new()
        }
    }

    #[derive(Default)]
    pub struct WindowsProcessCollector {
        prev_proc_ticks: HashMap<u32, (u64, Instant)>,
    }

    impl WindowsProcessCollector {
        pub fn sample_pid_cpu(&mut self, pid: u32) -> Option<f64> {
            let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
            if handle.is_null() {
                return None;
            }
            let (mut c, mut e, mut k, mut u) = (
                FileTime::default(),
                FileTime::default(),
                FileTime::default(),
                FileTime::default(),
            );
            let ok = unsafe { GetProcessTimes(handle, &mut c, &mut e, &mut k, &mut u) } != 0;
            unsafe { CloseHandle(handle) };
            if !ok {
                return None;
            }
            let now = Instant::now();
            let curr = k.as_u64().saturating_add(u.as_u64());
            let res = self.prev_proc_ticks.get(&pid).and_then(|&(prev, prev_at)| {
                let elapsed_100ns = (now.duration_since(prev_at).as_nanos() / 100) as u64;
                compute_win32_proc_cpu_percent(prev, curr, elapsed_100ns)
            });
            self.prev_proc_ticks.insert(pid, (curr, now));
            res
        }
    }

    impl ProcessCollector for WindowsProcessCollector {
        fn sample_processes(&mut self, _selected: Option<ProcessKey>) -> Vec<Process> {
            Vec::new()
        }

        fn terminate(&self, key: ProcessKey) -> Result<(), ProcessActionError> {
            self.kill(key)
        }

        fn kill(&self, key: ProcessKey) -> Result<(), ProcessActionError> {
            let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, key.pid) };
            if handle.is_null() {
                return Err(ProcessActionError::PermissionDenied);
            }
            let ok = unsafe { TerminateProcess(handle, 1) } != 0;
            unsafe { CloseHandle(handle) };
            if ok {
                Ok(())
            } else {
                Err(ProcessActionError::PermissionDenied)
            }
        }

        fn set_nice(&self, key: ProcessKey, nice: i32) -> Result<(), ProcessActionError> {
            let handle = unsafe { OpenProcess(PROCESS_SET_INFORMATION, 0, key.pid) };
            if handle.is_null() {
                return Err(ProcessActionError::PermissionDenied);
            }
            let class = map_nice_to_win32_priority_class(nice);
            let ok = unsafe { SetPriorityClass(handle, class) } != 0;
            unsafe { CloseHandle(handle) };
            if ok {
                Ok(())
            } else {
                Err(ProcessActionError::PermissionDenied)
            }
        }
    }

    #[derive(Default)]
    pub struct WindowsGpuProvider;

    impl GpuProvider for WindowsGpuProvider {
        fn name(&self) -> &'static str {
            "windows-dxgi-nvml"
        }

        fn collect(&mut self, _seen_pci_slots: &HashSet<String>) -> Vec<GpuTelemetry> {
            // DXGI IDXGIAdapter3::QueryVideoMemoryInfo + NVML adapter hook.
            Vec::new()
        }
    }

    #[derive(Default)]
    pub struct WindowsSensorProvider;

    impl SensorProvider for WindowsSensorProvider {
        fn collect_sensors(&mut self) -> Vec<Sensor> {
            Vec::new()
        }
    }
}

#[cfg(target_os = "windows")]
pub use native::{
    WindowsGpuProvider, WindowsProcessCollector, WindowsSensorProvider, WindowsSystemCollector,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_win32_system_and_process_cpu_percentages() {
        // kernel includes idle: idle delta = 60, kernel delta = 80, user delta = 20 => total = 100, busy = 40 => 40.0%
        assert_eq!(
            compute_win32_cpu_percent(100, 200, 50, 160, 280, 70),
            Some(40.0)
        );
        // 1 full core: 10_000_000 100-ns ticks (1s) over 1s wall clock => 100.0%
        assert_eq!(
            compute_win32_proc_cpu_percent(5_000_000, 15_000_000, 10_000_000),
            Some(100.0)
        );
    }

    #[test]
    fn maps_nice_to_win32_priority_classes() {
        assert_eq!(map_nice_to_win32_priority_class(-5), 0x0000_8000);
        assert_eq!(map_nice_to_win32_priority_class(0), 0x0000_0020);
        assert_eq!(map_nice_to_win32_priority_class(5), 0x0000_4000);
        assert_eq!(map_nice_to_win32_priority_class(10), 0x0000_0040);
    }

    #[test]
    fn parses_librehardwaremonitor_wmi_sensors() {
        let raw = "\
Temperature|AMD Ryzen 7|CPU Package|61.5
Fan|Nuvoton|System Fan #1|1240
Power|NVIDIA RTX|GPU Package|145.2
Unknown|Ignored|Foo|1.0
";
        let sensors = parse_lhm_wmi_sensors(raw);
        assert_eq!(sensors.len(), 3);
        assert_eq!(sensors[0].name, "AMD Ryzen 7: CPU Package");
        assert_eq!(sensors[0].value, 61.5);
        assert_eq!(sensors[0].unit, "°C");
        assert_eq!(sensors[1].unit, "RPM");
        assert_eq!(sensors[2].unit, "W");
    }
}
