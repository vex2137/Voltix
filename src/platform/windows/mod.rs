//! Windows native backend implementing `SystemCollector`, `ProcessCollector`,
//! `GpuProvider`, and `SensorProvider` using Win32 APIs (`GetSystemTimes`,
//! `GlobalMemoryStatusEx`, `GetDiskFreeSpaceExW`, `GetIfTable2`,
//! `GetSystemPowerStatus`, `EnumDisplayDevicesW`, `CreateToolhelp32Snapshot`),
//! dynamic NVML (`nvml.dll` via `nvml-wrapper`), and LibreHardwareMonitor WMI parsing.

use crate::models::telemetry::GpuVendor;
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

/// Normalizes Windows `ProductName` registry values so Windows 11 builds (`>= 22000`)
/// display as Windows 11 instead of Windows 10.
pub fn normalize_windows_product_name(product_name: &str, build_number: Option<u32>) -> String {
    let trimmed = product_name.trim();
    if trimmed.is_empty() {
        return "Windows".to_string();
    }
    if build_number.is_some_and(|b| b >= 22000) && trimmed.contains("Windows 10") {
        trimmed.replacen("Windows 10", "Windows 11", 1)
    } else {
        trimmed.to_string()
    }
}

/// Infers GPU vendor from a Windows display adapter name string.
pub fn infer_gpu_vendor_from_name(name: &str) -> (GpuVendor, &'static str) {
    let lower = name.to_ascii_lowercase();
    if lower.contains("nvidia") || lower.contains("geforce") || lower.contains("quadro") {
        (GpuVendor::Nvidia, "NVIDIA")
    } else if lower.contains("amd") || lower.contains("radeon") || lower.contains("ati ") {
        (GpuVendor::Amd, "AMD")
    } else if lower.contains("intel")
        || lower.contains("uhd graphics")
        || lower.contains("iris")
        || lower.contains("arc")
    {
        (GpuVendor::Intel, "Intel")
    } else {
        (GpuVendor::Other, "Other")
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
    use std::ptr::{null, null_mut};
    use std::time::Instant;

    use nvml_wrapper::enum_wrappers::device::{Clock, TemperatureSensor};
    use nvml_wrapper::error::NvmlError;
    use nvml_wrapper::Nvml;
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplayDevicesW, DISPLAY_DEVICEW, DISPLAY_DEVICE_ACTIVE,
    };
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetIfTable2, MIB_IF_TABLE2,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
    };
    use windows_sys::Win32::System::SystemInformation::{
        GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, GetSystemTimes, OpenProcess, SetPriorityClass, TerminateProcess,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION, PROCESS_TERMINATE,
    };

    use crate::models::metrics::MetricValue;
    use crate::models::telemetry::{
        CpuTelemetry, CpuUtilizationScope, GpuTelemetry, MemoryTelemetry, StorageDeviceTelemetry,
        SystemInfo,
    };
    use crate::monitoring::extended::Battery;
    use crate::monitoring::processes::{Process, ProcessActionError, ProcessKey};
    use crate::platform::{GpuProvider, ProcessCollector, SensorProvider, SystemCollector};

    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;

    fn filetime_to_u64(ft: FILETIME) -> u64 {
        ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn from_wide_nul(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len]).trim().to_string()
    }

    fn read_hklm_string(subkey: &str, value: &str) -> Option<String> {
        let subkey_w = to_wide_null(subkey);
        let value_w = to_wide_null(value);
        let mut buf = [0u16; 256];
        let mut bytes = (buf.len() * size_of::<u16>()) as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                subkey_w.as_ptr(),
                value_w.as_ptr(),
                RRF_RT_REG_SZ,
                null_mut(),
                buf.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        if status == 0 {
            let s = from_wide_nul(&buf);
            (!s.is_empty()).then_some(s)
        } else {
            None
        }
    }

    fn read_hklm_dword(subkey: &str, value: &str) -> Option<u32> {
        let subkey_w = to_wide_null(subkey);
        let value_w = to_wide_null(value);
        let mut out: u32 = 0;
        let mut bytes = size_of::<u32>() as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                subkey_w.as_ptr(),
                value_w.as_ptr(),
                RRF_RT_REG_DWORD,
                null_mut(),
                (&mut out as *mut u32).cast(),
                &mut bytes,
            )
        };
        (status == 0).then_some(out)
    }

    pub fn collect_windows_system_info() -> SystemInfo {
        let uptime_seconds = unsafe { GetTickCount64() } / 1000;
        let cv_key = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
        let build_str = read_hklm_string(cv_key, "CurrentBuildNumber");
        let build_num = build_str.as_deref().and_then(|s| s.parse::<u32>().ok());
        let product = read_hklm_string(cv_key, "ProductName")
            .map(|p| normalize_windows_product_name(&p, build_num))
            .unwrap_or_else(|| "Windows".to_string());
        let display_ver = read_hklm_string(cv_key, "DisplayVersion");
        let os_label = match display_ver {
            Some(ver) if !product.contains(&ver) => format!("{product} {ver}"),
            _ => product,
        };
        let kernel = match build_str {
            Some(b) => MetricValue::Available(format!("Windows NT 10.0.{b}")),
            None => MetricValue::Available("Windows NT".into()),
        };

        SystemInfo {
            os_name: MetricValue::Available(os_label),
            kernel_version: kernel,
            architecture: std::env::consts::ARCH.to_string(),
            hostname: std::env::var("COMPUTERNAME")
                .map(MetricValue::Available)
                .unwrap_or_else(|_| MetricValue::Unavailable("Hostname unavailable".into())),
            uptime_seconds: MetricValue::Available(uptime_seconds),
        }
    }

    pub fn collect_windows_memory() -> MemoryTelemetry {
        let mut status = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as u32,
            dwMemoryLoad: 0,
            ullTotalPhys: 0,
            ullAvailPhys: 0,
            ullTotalPageFile: 0,
            ullAvailPageFile: 0,
            ullTotalVirtual: 0,
            ullAvailVirtual: 0,
            ullAvailExtendedVirtual: 0,
        };
        if unsafe { GlobalMemoryStatusEx(&mut status) } != 0 && status.ullTotalPhys > 0 {
            let total = status.ullTotalPhys;
            let avail = status.ullAvailPhys;
            let used = total.saturating_sub(avail);
            let pct = (used as f64 / total as f64) * 100.0;
            let swap_total = status.ullTotalPageFile.saturating_sub(total);
            let swap_used = status
                .ullTotalPageFile
                .saturating_sub(status.ullAvailPageFile)
                .saturating_sub(used)
                .min(swap_total);
            let swap_pct = if swap_total > 0 {
                MetricValue::Available((swap_used as f64 / swap_total as f64) * 100.0)
            } else {
                MetricValue::Available(0.0)
            };
            MemoryTelemetry {
                total_bytes: MetricValue::Available(total),
                used_bytes: MetricValue::Available(used),
                available_bytes: MetricValue::Available(avail),
                utilization_percent: MetricValue::Available(pct),
                swap_total_bytes: MetricValue::Available(swap_total),
                swap_used_bytes: MetricValue::Available(swap_used),
                swap_utilization_percent: swap_pct,
            }
        } else {
            let reason = "GlobalMemoryStatusEx failed".to_string();
            MemoryTelemetry {
                total_bytes: MetricValue::Unavailable(reason.clone()),
                used_bytes: MetricValue::Unavailable(reason.clone()),
                available_bytes: MetricValue::Unavailable(reason.clone()),
                utilization_percent: MetricValue::Unavailable(reason.clone()),
                swap_total_bytes: MetricValue::Unavailable(reason.clone()),
                swap_used_bytes: MetricValue::Unavailable(reason.clone()),
                swap_utilization_percent: MetricValue::Unavailable(reason),
            }
        }
    }

    pub fn collect_windows_storage() -> Vec<StorageDeviceTelemetry> {
        let mask = unsafe { GetLogicalDrives() };
        let mut drives = Vec::new();

        for idx in 0..26u8 {
            if (mask & (1u32 << idx)) == 0 {
                continue;
            }
            let letter = (b'A' + idx) as char;
            let mount_point = format!("{letter}:\\");
            let root_w = to_wide_null(&mount_point);

            let dtype = unsafe { GetDriveTypeW(root_w.as_ptr()) };
            if dtype != DRIVE_FIXED && dtype != DRIVE_REMOVABLE {
                continue;
            }

            let mut free_avail: u64 = 0;
            let mut total_bytes: u64 = 0;
            let mut total_free: u64 = 0;
            let ok = unsafe {
                GetDiskFreeSpaceExW(
                    root_w.as_ptr(),
                    &mut free_avail,
                    &mut total_bytes,
                    &mut total_free,
                )
            };
            if ok == 0 || total_bytes == 0 {
                continue;
            }

            let mut vol_name_buf = [0u16; 128];
            let mut fs_name_buf = [0u16; 64];
            let vol_ok = unsafe {
                GetVolumeInformationW(
                    root_w.as_ptr(),
                    vol_name_buf.as_mut_ptr(),
                    vol_name_buf.len() as u32,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    fs_name_buf.as_mut_ptr(),
                    fs_name_buf.len() as u32,
                )
            };
            let (label, fs_name) = if vol_ok != 0 {
                let lbl = from_wide_nul(&vol_name_buf);
                let fs = from_wide_nul(&fs_name_buf);
                (
                    if lbl.is_empty() {
                        format!("{letter}:")
                    } else {
                        format!("{letter}: ({lbl})")
                    },
                    if fs.is_empty() {
                        "NTFS".to_string()
                    } else {
                        fs
                    },
                )
            } else {
                (format!("{letter}:"), "Unknown".to_string())
            };

            let used = total_bytes.saturating_sub(total_free);
            let pct = ((used as f64 / total_bytes as f64) * 100.0).clamp(0.0, 100.0);
            drives.push(StorageDeviceTelemetry {
                device: label,
                mount_point,
                filesystem: fs_name,
                total_bytes: MetricValue::Available(total_bytes),
                used_bytes: MetricValue::Available(used),
                available_bytes: MetricValue::Available(free_avail),
                utilization_percent: MetricValue::Available(pct),
            });
        }

        drives
    }

    pub fn collect_windows_network_counters() -> Option<Vec<(String, u64, u64)>> {
        let mut table_ptr: *mut MIB_IF_TABLE2 = null_mut();
        let status = unsafe { GetIfTable2(&mut table_ptr) };
        if status != 0 || table_ptr.is_null() {
            return None;
        }
        let mut out = Vec::new();
        unsafe {
            let count = (*table_ptr).NumEntries as usize;
            let rows = std::slice::from_raw_parts((*table_ptr).Table.as_ptr(), count);
            for row in rows {
                if row.Type == IF_TYPE_SOFTWARE_LOOPBACK || row.OperStatus != IfOperStatusUp {
                    continue;
                }
                if row.InOctets == 0 && row.OutOctets == 0 {
                    continue;
                }
                let alias = from_wide_nul(&row.Alias);
                let name = if alias.is_empty() {
                    from_wide_nul(&row.Description)
                } else {
                    alias
                };
                if !name.is_empty() {
                    out.push((name, row.InOctets, row.OutOctets));
                }
            }
            FreeMibTable(table_ptr.cast());
        }
        Some(out)
    }

    pub fn collect_windows_battery() -> Option<Battery> {
        let mut status = SYSTEM_POWER_STATUS {
            ACLineStatus: 0,
            BatteryFlag: 0,
            BatteryLifePercent: 255,
            SystemStatusFlag: 0,
            BatteryLifeTime: 0,
            BatteryFullLifeTime: 0,
        };
        if unsafe { GetSystemPowerStatus(&mut status) } == 0 {
            return None;
        }
        // 128 == no system battery; 255 == unknown percentage.
        if (status.BatteryFlag & 128) != 0 || status.BatteryLifePercent > 100 {
            return None;
        }
        let charging = (status.BatteryFlag & 8) != 0;
        let on_ac = status.ACLineStatus == 1;
        let bat_status = if charging {
            2 // Charging
        } else if on_ac && status.BatteryLifePercent >= 99 {
            5 // Full
        } else {
            3 // Discharging
        };
        Some(Battery {
            percent: Some(status.BatteryLifePercent as f64),
            status: bat_status,
            source: if on_ac { 1 } else { 0 },
            ..Battery::default()
        })
    }

    pub struct WindowsSystemCollector {
        prev_times: Option<(u64, u64, u64)>,
        cpu_model: MetricValue<String>,
        cpu_vendor: MetricValue<String>,
        cpu_base_mhz: MetricValue<f64>,
    }

    impl Default for WindowsSystemCollector {
        fn default() -> Self {
            Self::new()
        }
    }

    impl WindowsSystemCollector {
        pub fn new() -> Self {
            let cpu_key = r"HARDWARE\DESCRIPTION\System\CentralProcessor\0";
            let cpu_model = read_hklm_string(cpu_key, "ProcessorNameString")
                .or_else(|| std::env::var("PROCESSOR_IDENTIFIER").ok())
                .map(MetricValue::Available)
                .unwrap_or_else(|| MetricValue::Unavailable("Win32 CPU".into()));
            let cpu_vendor = read_hklm_string(cpu_key, "VendorIdentifier")
                .map(MetricValue::Available)
                .unwrap_or_else(|| MetricValue::Unavailable("Win32".into()));
            let cpu_base_mhz = read_hklm_dword(cpu_key, "~MHz")
                .filter(|&mhz| mhz > 0)
                .map(|mhz| MetricValue::Available(mhz as f64))
                .unwrap_or_else(|| MetricValue::Unavailable("Requires PDH counter".into()));

            // Capture baseline CPU times immediately so the first UI poll has a delta.
            let (mut idle, mut kernel, mut user) = (
                FILETIME {
                    dwLowDateTime: 0,
                    dwHighDateTime: 0,
                },
                FILETIME {
                    dwLowDateTime: 0,
                    dwHighDateTime: 0,
                },
                FILETIME {
                    dwLowDateTime: 0,
                    dwHighDateTime: 0,
                },
            );
            let prev_times = if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } != 0 {
                Some((
                    filetime_to_u64(idle),
                    filetime_to_u64(kernel),
                    filetime_to_u64(user),
                ))
            } else {
                None
            };

            Self {
                prev_times,
                cpu_model,
                cpu_vendor,
                cpu_base_mhz,
            }
        }
    }

    impl SystemCollector for WindowsSystemCollector {
        fn collect_system(&mut self) -> SystemInfo {
            collect_windows_system_info()
        }

        fn collect_cpu(&mut self) -> CpuTelemetry {
            let (mut idle, mut kernel, mut user) = (
                FILETIME {
                    dwLowDateTime: 0,
                    dwHighDateTime: 0,
                },
                FILETIME {
                    dwLowDateTime: 0,
                    dwHighDateTime: 0,
                },
                FILETIME {
                    dwLowDateTime: 0,
                    dwHighDateTime: 0,
                },
            );
            let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } != 0;
            let curr = (
                filetime_to_u64(idle),
                filetime_to_u64(kernel),
                filetime_to_u64(user),
            );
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
                .map(|n| n.get())
                .unwrap_or(1);
            CpuTelemetry {
                model_name: self.cpu_model.clone(),
                vendor: self.cpu_vendor.clone(),
                architecture: std::env::consts::ARCH.to_string(),
                physical_cores: MetricValue::Unavailable(
                    "Requires Win32 GetLogicalProcessorInformationEx".into(),
                ),
                logical_cpus: MetricValue::Available(logical),
                utilization_scope: if overall.is_available() {
                    CpuUtilizationScope::SystemWide
                } else {
                    CpuUtilizationScope::Unavailable
                },
                overall_utilization: overall,
                process_utilization: MetricValue::Unsupported("System-wide scope active".into()),
                average_frequency_mhz: self.cpu_base_mhz.clone(),
                temperature_celsius: MetricValue::Unsupported(
                    "Requires LibreHardwareMonitor WMI".into(),
                ),
                temperature_source: None,
                per_core: Vec::new(),
            }
        }

        fn collect_memory(&mut self) -> MemoryTelemetry {
            collect_windows_memory()
        }

        fn collect_storage(&mut self) -> Vec<StorageDeviceTelemetry> {
            collect_windows_storage()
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
            let zero = FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            };
            let (mut c, mut e, mut k, mut u) = (zero, zero, zero, zero);
            let ok = unsafe { GetProcessTimes(handle, &mut c, &mut e, &mut k, &mut u) } != 0;
            unsafe { CloseHandle(handle) };
            if !ok {
                return None;
            }
            let now = Instant::now();
            let curr = filetime_to_u64(k).saturating_add(filetime_to_u64(u));
            let res = self.prev_proc_ticks.get(&pid).and_then(|&(prev, prev_at)| {
                let elapsed_100ns = (now.duration_since(prev_at).as_nanos() / 100) as u64;
                compute_win32_proc_cpu_percent(prev, curr, elapsed_100ns)
            });
            self.prev_proc_ticks.insert(pid, (curr, now));
            res
        }

        fn sample_pid_memory_bytes(pid: u32) -> u64 {
            let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
            if handle.is_null() {
                return 0;
            }
            let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
            counters.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            let ok = unsafe {
                K32GetProcessMemoryInfo(
                    handle,
                    &mut counters,
                    size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
                )
            };
            unsafe { CloseHandle(handle) };
            if ok != 0 {
                counters.WorkingSetSize as u64
            } else {
                0
            }
        }
    }

    impl ProcessCollector for WindowsProcessCollector {
        fn sample_processes(&mut self, _selected: Option<ProcessKey>) -> Vec<Process> {
            let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
            if snap == INVALID_HANDLE_VALUE || snap.is_null() {
                return Vec::new();
            }
            let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
            entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
            let mut rows = Vec::new();
            let mut seen_pids = HashSet::new();

            if unsafe { Process32FirstW(snap, &mut entry) } != 0 {
                loop {
                    let pid = entry.th32ProcessID;
                    if pid > 0 {
                        seen_pids.insert(pid);
                        let name = from_wide_nul(&entry.szExeFile);
                        let cpu_percent = self.sample_pid_cpu(pid);
                        let memory_bytes = Self::sample_pid_memory_bytes(pid);
                        rows.push(Process {
                            pid,
                            start_ticks: 0,
                            ppid: entry.th32ParentProcessID,
                            uid: None,
                            user: String::new(),
                            name,
                            state: 'R',
                            cpu_percent,
                            memory: memory_bytes,
                            threads: Some(entry.cntThreads as u64),
                            nice: None,
                        });
                    }
                    if unsafe { Process32NextW(snap, &mut entry) } == 0 {
                        break;
                    }
                }
            }
            unsafe { CloseHandle(snap) };
            self.prev_proc_ticks
                .retain(|pid, _| seen_pids.contains(pid));
            rows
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

    fn map_nvml_error<T>(err: &NvmlError) -> MetricValue<T> {
        match err {
            NvmlError::NotSupported => MetricValue::Unsupported("Not supported by NVML".into()),
            NvmlError::NoPermission => {
                MetricValue::PermissionError("NVML permission denied".into())
            }
            other => MetricValue::Unavailable(other.to_string()),
        }
    }

    #[derive(Default)]
    pub struct WindowsGpuProvider {
        nvml: Option<Nvml>,
        nvml_init_attempted: bool,
    }

    impl WindowsGpuProvider {
        pub fn new() -> Self {
            Self::default()
        }

        fn ensure_nvml(&mut self) -> Option<&Nvml> {
            if !self.nvml_init_attempted {
                self.nvml_init_attempted = true;
                match Nvml::init() {
                    Ok(instance) => {
                        log::info!("Windows NVML initialized successfully");
                        self.nvml = Some(instance);
                    }
                    Err(err) => {
                        log::info!("Windows NVML unavailable: {err}");
                        self.nvml = None;
                    }
                }
            }
            self.nvml.as_ref()
        }

        fn collect_nvml(&mut self, seen_pci_slots: &HashSet<String>) -> Vec<GpuTelemetry> {
            let Some(nvml) = self.ensure_nvml() else {
                return Vec::new();
            };
            let driver_version = match nvml.sys_driver_version() {
                Ok(v) => MetricValue::Available(v),
                Err(err) => map_nvml_error(&err),
            };
            let Ok(count) = nvml.device_count() else {
                return Vec::new();
            };

            let mut out = Vec::with_capacity(count as usize);
            for index in 0..count {
                let Ok(device) = nvml.device_by_index(index) else {
                    continue;
                };
                let pci_slot = device.pci_info().ok().map(|p| {
                    let s = p.bus_id.to_ascii_lowercase();
                    if s.len() == 16 && s.starts_with("0000") {
                        s[4..].to_string()
                    } else {
                        s
                    }
                });
                if let Some(slot) = &pci_slot {
                    if seen_pci_slots.contains(slot) {
                        continue;
                    }
                }
                let name = device
                    .name()
                    .unwrap_or_else(|_| format!("NVIDIA GPU #{index}"));
                let utilization_percent = match device.utilization_rates() {
                    Ok(u) => MetricValue::Available(u.gpu as f64),
                    Err(err) => map_nvml_error(&err),
                };
                let (vram_total_bytes, vram_used_bytes, vram_free_bytes, vram_utilization_percent) =
                    match device.memory_info() {
                        Ok(mem) => {
                            let pct = if mem.total > 0 {
                                MetricValue::Available((mem.used as f64 / mem.total as f64) * 100.0)
                            } else {
                                MetricValue::Unavailable("Reported total VRAM is zero".into())
                            };
                            (
                                MetricValue::Available(mem.total),
                                MetricValue::Available(mem.used),
                                MetricValue::Available(mem.free),
                                pct,
                            )
                        }
                        Err(err) => (
                            map_nvml_error(&err),
                            map_nvml_error(&err),
                            map_nvml_error(&err),
                            map_nvml_error(&err),
                        ),
                    };
                let temperature_celsius = match device.temperature(TemperatureSensor::Gpu) {
                    Ok(t) => MetricValue::Available(t as f64),
                    Err(err) => map_nvml_error(&err),
                };
                let core_clock_mhz = match device.clock_info(Clock::Graphics) {
                    Ok(mhz) => MetricValue::Available(mhz),
                    Err(err) => map_nvml_error(&err),
                };
                let memory_clock_mhz = match device.clock_info(Clock::Memory) {
                    Ok(mhz) => MetricValue::Available(mhz),
                    Err(err) => map_nvml_error(&err),
                };
                let power_draw_watts = match device.power_usage() {
                    Ok(mw) => MetricValue::Available(mw as f64 / 1000.0),
                    Err(err) => map_nvml_error(&err),
                };
                let power_limit_watts = match device.enforced_power_limit() {
                    Ok(mw) => MetricValue::Available(mw as f64 / 1000.0),
                    Err(_) => match device.power_management_limit() {
                        Ok(mw) => MetricValue::Available(mw as f64 / 1000.0),
                        Err(err) => map_nvml_error(&err),
                    },
                };
                let (power_limit_min_watts, power_limit_max_watts) =
                    match device.power_management_limit_constraints() {
                        Ok(c) if c.max_limit > 0 => (
                            MetricValue::Available(c.min_limit as f64 / 1000.0),
                            MetricValue::Available(c.max_limit as f64 / 1000.0),
                        ),
                        _ => (
                            MetricValue::Unsupported("Power limit min unavailable".into()),
                            MetricValue::Unsupported("Power limit max unavailable".into()),
                        ),
                    };
                let fan_speed_percent = match device.fan_speed(0) {
                    Ok(pct) => MetricValue::Available(pct),
                    Err(err) => map_nvml_error(&err),
                };
                let pcie_link = match (
                    device.current_pcie_link_gen(),
                    device.current_pcie_link_width(),
                ) {
                    (Ok(gen), Ok(width)) => MetricValue::Available(format!("Gen{gen} x{width}")),
                    _ => MetricValue::Unavailable("PCIe link unavailable".into()),
                };

                out.push(GpuTelemetry {
                    id: format!("nvml:{index}"),
                    name,
                    vendor: GpuVendor::Nvidia,
                    vendor_name: "NVIDIA".into(),
                    pci_slot,
                    driver_version: driver_version.clone(),
                    utilization_percent,
                    vram_total_bytes,
                    vram_used_bytes,
                    vram_free_bytes,
                    vram_utilization_percent,
                    temperature_celsius,
                    hotspot_temperature_celsius: MetricValue::Unsupported(
                        "Hotspot sensor not exposed by NVML".into(),
                    ),
                    core_clock_mhz,
                    memory_clock_mhz,
                    power_draw_watts,
                    power_limit_watts,
                    power_limit_min_watts,
                    power_limit_max_watts,
                    voltage_mv: MetricValue::Unsupported("Voltage not exposed by NVML".into()),
                    fan_rpm: MetricValue::Unsupported("Fan RPM not exposed by NVML".into()),
                    fan_speed_percent,
                    pcie_link,
                });
            }
            out
        }

        fn collect_display_adapters(existing_names: &HashSet<String>) -> Vec<GpuTelemetry> {
            let mut gpus = Vec::new();
            let mut seen_adapter_names = existing_names.clone();

            for dev_num in 0..32u32 {
                let mut dev: DISPLAY_DEVICEW = unsafe { std::mem::zeroed() };
                dev.cb = size_of::<DISPLAY_DEVICEW>() as u32;
                let ok = unsafe { EnumDisplayDevicesW(null(), dev_num, &mut dev, 0) };
                if ok == 0 {
                    break;
                }
                if (dev.StateFlags & DISPLAY_DEVICE_ACTIVE) == 0 {
                    continue;
                }
                let name = from_wide_nul(&dev.DeviceString);
                if name.is_empty()
                    || name.to_ascii_lowercase().contains("microsoft basic")
                    || !seen_adapter_names.insert(name.to_ascii_lowercase())
                {
                    continue;
                }
                let (vendor, vendor_name) = infer_gpu_vendor_from_name(&name);
                fn unavail<T>() -> MetricValue<T> {
                    MetricValue::Unavailable("Requires vendor driver telemetry on Windows".into())
                }
                gpus.push(GpuTelemetry {
                    id: format!("win-display:{dev_num}"),
                    name,
                    vendor,
                    vendor_name: vendor_name.into(),
                    pci_slot: None,
                    driver_version: unavail(),
                    utilization_percent: unavail(),
                    vram_total_bytes: unavail(),
                    vram_used_bytes: unavail(),
                    vram_free_bytes: unavail(),
                    vram_utilization_percent: unavail(),
                    temperature_celsius: unavail(),
                    hotspot_temperature_celsius: unavail(),
                    core_clock_mhz: unavail(),
                    memory_clock_mhz: unavail(),
                    power_draw_watts: unavail(),
                    power_limit_watts: unavail(),
                    power_limit_min_watts: unavail(),
                    power_limit_max_watts: unavail(),
                    voltage_mv: unavail(),
                    fan_rpm: unavail(),
                    fan_speed_percent: unavail(),
                    pcie_link: unavail(),
                });
            }
            gpus
        }
    }

    impl GpuProvider for WindowsGpuProvider {
        fn name(&self) -> &'static str {
            "windows-nvml-display"
        }

        fn collect(&mut self, seen_pci_slots: &HashSet<String>) -> Vec<GpuTelemetry> {
            let mut gpus = self.collect_nvml(seen_pci_slots);
            let existing: HashSet<String> =
                gpus.iter().map(|g| g.name.to_ascii_lowercase()).collect();
            gpus.extend(Self::collect_display_adapters(&existing));
            gpus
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
    collect_windows_battery, collect_windows_memory, collect_windows_network_counters,
    collect_windows_storage, collect_windows_system_info, WindowsGpuProvider,
    WindowsProcessCollector, WindowsSensorProvider, WindowsSystemCollector,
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
    fn normalizes_windows_11_product_name_and_infers_gpu_vendor() {
        assert_eq!(
            normalize_windows_product_name("Windows 10 Pro", Some(22631)),
            "Windows 11 Pro"
        );
        assert_eq!(
            normalize_windows_product_name("Windows 10 Pro", Some(19045)),
            "Windows 10 Pro"
        );
        assert_eq!(
            infer_gpu_vendor_from_name("NVIDIA GeForce RTX 4060").0,
            GpuVendor::Nvidia
        );
        assert_eq!(
            infer_gpu_vendor_from_name("AMD Radeon RX 7800 XT").0,
            GpuVendor::Amd
        );
        assert_eq!(
            infer_gpu_vendor_from_name("Intel(R) Arc(TM) A770").0,
            GpuVendor::Intel
        );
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
