//! Strict cross-platform isolation: shared backend traits, `PlatformCapabilities`,
//! and OS-specific module dispatch (`linux`, `windows`, `android`).

use std::sync::atomic::AtomicBool;

use crate::benchmarks::{
    run_disk_benchmark, run_ram_benchmark, BenchmarkError, BenchmarkProgress, DiskBenchmarkConfig,
    DiskBenchmarkResult, RamBenchmarkConfig, RamBenchmarkResult,
};
use crate::models::telemetry::{CpuTelemetry, MemoryTelemetry, StorageDeviceTelemetry, SystemInfo};
use crate::monitoring::extended::Sensor;
use crate::monitoring::processes::{Process, ProcessActionError, ProcessKey};

pub use crate::monitoring::gpu::GpuProvider;

#[cfg(target_os = "android")]
pub mod android;
#[cfg(target_os = "android")]
pub mod android_bridge;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
pub mod renderer;
pub mod windows;

pub mod gpu_probe;

/// Runtime capability flags exposed to the Slint UI so unsupported desktop/OS
/// controls are cleanly hidden or disabled instead of showing "Unavailable".
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct PlatformCapabilities {
    pub os_family: &'static str,
    pub can_tune_gpu: bool,
    pub can_kill_processes: bool,
    pub has_per_process_cpu: bool,
    pub has_mangohud_studio: bool,
    pub has_benchmarks: bool,
    pub has_hwmon_sensors: bool,
}

impl PlatformCapabilities {
    pub const fn for_linux() -> Self {
        Self {
            os_family: "linux",
            can_tune_gpu: true,
            can_kill_processes: true,
            has_per_process_cpu: true,
            has_mangohud_studio: true,
            has_benchmarks: true,
            has_hwmon_sensors: true,
        }
    }

    pub const fn for_windows() -> Self {
        Self {
            os_family: "windows",
            can_tune_gpu: false,
            can_kill_processes: true,
            has_per_process_cpu: true,
            has_mangohud_studio: false,
            has_benchmarks: true,
            has_hwmon_sensors: true,
        }
    }

    pub const fn for_android() -> Self {
        Self {
            os_family: "android",
            can_tune_gpu: false,
            can_kill_processes: false,
            has_per_process_cpu: false,
            has_mangohud_studio: false,
            has_benchmarks: false,
            has_hwmon_sensors: false,
        }
    }

    pub const fn current() -> Self {
        #[cfg(target_os = "linux")]
        {
            Self::for_linux()
        }
        #[cfg(target_os = "windows")]
        {
            Self::for_windows()
        }
        #[cfg(target_os = "android")]
        {
            Self::for_android()
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "android")))]
        {
            Self {
                os_family: "other",
                can_tune_gpu: false,
                can_kill_processes: false,
                has_per_process_cpu: false,
                has_mangohud_studio: false,
                has_benchmarks: true,
                has_hwmon_sensors: false,
            }
        }
    }
}

pub trait SystemCollector: Send {
    fn collect_system(&mut self) -> SystemInfo;
    fn collect_cpu(&mut self) -> CpuTelemetry;
    fn collect_memory(&mut self) -> MemoryTelemetry;
    fn collect_storage(&mut self) -> Vec<StorageDeviceTelemetry>;
}

pub trait ProcessCollector: Send {
    fn sample_processes(&mut self, selected: Option<ProcessKey>) -> Vec<Process>;
    fn terminate(&self, key: ProcessKey) -> Result<(), ProcessActionError>;
    fn kill(&self, key: ProcessKey) -> Result<(), ProcessActionError>;
    fn set_nice(&self, key: ProcessKey, nice: i32) -> Result<(), ProcessActionError>;
}

pub trait SensorProvider: Send {
    fn collect_sensors(&mut self) -> Vec<Sensor>;
}

pub trait BenchmarkRunner: Send {
    fn run_disk(
        &self,
        config: &DiskBenchmarkConfig,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(BenchmarkProgress),
    ) -> Result<DiskBenchmarkResult, BenchmarkError>;

    fn run_ram(
        &self,
        config: &RamBenchmarkConfig,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(BenchmarkProgress),
    ) -> Result<RamBenchmarkResult, BenchmarkError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultBenchmarkRunner;

impl BenchmarkRunner for DefaultBenchmarkRunner {
    fn run_disk(
        &self,
        config: &DiskBenchmarkConfig,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(BenchmarkProgress),
    ) -> Result<DiskBenchmarkResult, BenchmarkError> {
        run_disk_benchmark(config, cancel, on_progress)
    }

    fn run_ram(
        &self,
        config: &RamBenchmarkConfig,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(BenchmarkProgress),
    ) -> Result<RamBenchmarkResult, BenchmarkError> {
        run_ram_benchmark(config, cancel, on_progress)
    }
}

/// Returns `true` when Voltix is running inside a Linux Flatpak sandbox
/// (detected via `/.flatpak-info` or `VOLTIX_FLATPAK=1`).
pub fn is_flatpak() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::path::Path::new("/.flatpak-info").exists()
            || std::env::var_os("VOLTIX_FLATPAK").is_some()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

pub fn detect_system_dark_mode() -> bool {
    #[cfg(target_os = "linux")]
    {
        linux::system_theme::is_dark_theme_preferred()
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::PlatformCapabilities;

    #[test]
    fn platform_capabilities_hide_unsupported_features_per_os() {
        let linux = PlatformCapabilities::for_linux();
        assert!(linux.can_tune_gpu && linux.can_kill_processes && linux.has_mangohud_studio);

        let win = PlatformCapabilities::for_windows();
        assert!(win.can_kill_processes && win.has_per_process_cpu && !win.has_mangohud_studio);

        let android = PlatformCapabilities::for_android();
        assert!(
            !android.can_tune_gpu
                && !android.can_kill_processes
                && !android.has_mangohud_studio
                && !android.has_benchmarks
        );
    }
}
