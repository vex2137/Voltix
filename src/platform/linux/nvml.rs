use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use nvml_wrapper::enum_wrappers::device::{Clock, TemperatureSensor};
use nvml_wrapper::error::NvmlError;
use nvml_wrapper::Nvml;

use crate::models::metrics::MetricValue;
use crate::models::telemetry::{GpuTelemetry, GpuVendor};
use crate::monitoring::gpu::GpuProvider;
use crate::platform::linux::drm::read_pcie_link_sysfs;
use crate::platform::linux::hwmon::read_hwmon_microwatts_to_watts;

#[derive(Default)]
pub struct NvmlProvider {
    nvml: Option<Nvml>,
    init_attempted: bool,
}

impl NvmlProvider {
    pub fn new() -> Self {
        Self::default()
    }

    fn ensure_initialized(&mut self) -> Option<&Nvml> {
        if !self.init_attempted {
            self.init_attempted = true;
            match Nvml::init() {
                Ok(instance) => {
                    log::info!("NVML initialized successfully");
                    self.nvml = Some(instance);
                }
                Err(err) => {
                    log::info!("NVML unavailable (non-NVIDIA system or driver absent): {err}");
                    self.nvml = None;
                }
            }
        }
        self.nvml.as_ref()
    }

    pub fn collect(&mut self) -> Vec<GpuTelemetry> {
        let Some(nvml) = self.ensure_initialized() else {
            return Vec::new();
        };

        let driver_version = match nvml.sys_driver_version() {
            Ok(v) => MetricValue::Available(v),
            Err(err) => map_nvml_error(&err),
        };

        let count = match nvml.device_count() {
            Ok(c) => c,
            Err(err) => {
                log::warn!("NVML device_count failed: {err}");
                return Vec::new();
            }
        };

        let mut gpus = Vec::with_capacity(count as usize);
        for index in 0..count {
            let device = match nvml.device_by_index(index) {
                Ok(d) => d,
                Err(err) => {
                    log::warn!("NVML device_by_index({index}) failed: {err}");
                    continue;
                }
            };

            let name = device
                .name()
                .unwrap_or_else(|_| format!("NVIDIA GPU #{index}"));

            let pci_slot = device
                .pci_info()
                .ok()
                .map(|p| normalize_nvml_pci_bus_id(&p.bus_id));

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
                            MetricValue::Unavailable("Reported total VRAM is zero".to_string())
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

            let hwmon_dir = find_nvidia_hwmon(pci_slot.as_deref());

            let power_draw_watts = match device.power_usage() {
                Ok(mw) => MetricValue::Available(mw as f64 / 1000.0),
                Err(err) => read_hwmon_power_fallback(hwmon_dir.as_deref())
                    .unwrap_or_else(|| map_nvml_error(&err)),
            };

            let power_limit_watts = match device.enforced_power_limit() {
                Ok(mw) => MetricValue::Available(mw as f64 / 1000.0),
                Err(NvmlError::NotSupported) => match device.power_management_limit() {
                    Ok(mw) => MetricValue::Available(mw as f64 / 1000.0),
                    Err(err) => read_hwmon_power_cap_fallback(hwmon_dir.as_deref())
                        .unwrap_or_else(|| map_nvml_error(&err)),
                },
                Err(err) => read_hwmon_power_cap_fallback(hwmon_dir.as_deref())
                    .unwrap_or_else(|| map_nvml_error(&err)),
            };

            let (power_limit_min_watts, power_limit_max_watts) = match device
                .power_management_limit_constraints()
            {
                Ok(c) if c.max_limit > 0 => (
                    MetricValue::Available(c.min_limit as f64 / 1000.0),
                    MetricValue::Available(c.max_limit as f64 / 1000.0),
                ),
                _ => (
                    read_hwmon_microwatts_opt(hwmon_dir.as_deref(), "power1_cap_min")
                        .unwrap_or_else(|| {
                            MetricValue::Unsupported("Power limit min not exposed by NVML".into())
                        }),
                    read_hwmon_microwatts_opt(hwmon_dir.as_deref(), "power1_cap_max")
                        .unwrap_or_else(|| {
                            MetricValue::Unsupported("Power limit max not exposed by NVML".into())
                        }),
                ),
            };

            let voltage_mv =
                read_hwmon_u32_opt(hwmon_dir.as_deref(), "in0_input").unwrap_or_else(|| {
                    MetricValue::Unsupported("GPU voltage not exposed by NVML".into())
                });

            let fan_speed_percent = match device.fan_speed(0) {
                Ok(pct) => MetricValue::Available(pct),
                Err(err) => map_nvml_error(&err),
            };

            let fan_rpm = read_hwmon_fan_rpm_fallback(hwmon_dir.as_deref()).unwrap_or_else(|| {
                MetricValue::Unsupported("Fan RPM not exposed by NVML/hwmon".into())
            });

            let pcie_link = match (
                device.current_pcie_link_gen(),
                device.current_pcie_link_width(),
            ) {
                (Ok(gen_num), Ok(width)) if gen_num > 0 && width > 0 => {
                    MetricValue::Available(format!("PCIe Gen{gen_num} x{width}"))
                }
                _ => pci_slot
                    .as_deref()
                    .map(|slot| {
                        read_pcie_link_sysfs(&PathBuf::from("/sys/bus/pci/devices").join(slot))
                    })
                    .unwrap_or_else(|| {
                        MetricValue::Unsupported("PCIe link info unavailable".into())
                    }),
            };

            let hotspot_temperature_celsius =
                MetricValue::Unsupported("Hotspot temperature not exposed by NVML".into());

            gpus.push(GpuTelemetry {
                id: format!("nvml:{index}"),
                name,
                vendor: GpuVendor::Nvidia,
                vendor_name: "NVIDIA".to_string(),
                pci_slot,
                driver_version: driver_version.clone(),
                utilization_percent,
                vram_total_bytes,
                vram_used_bytes,
                vram_free_bytes,
                vram_utilization_percent,
                temperature_celsius,
                hotspot_temperature_celsius,
                core_clock_mhz,
                memory_clock_mhz,
                power_draw_watts,
                power_limit_watts,
                power_limit_min_watts,
                power_limit_max_watts,
                voltage_mv,
                fan_rpm,
                fan_speed_percent,
                pcie_link,
            });
        }

        gpus
    }
}

impl GpuProvider for NvmlProvider {
    fn name(&self) -> &'static str {
        "nvml"
    }

    fn collect(&mut self, seen_pci_slots: &HashSet<String>) -> Vec<GpuTelemetry> {
        NvmlProvider::collect(self)
            .into_iter()
            .filter(|gpu| {
                gpu.pci_slot
                    .as_ref()
                    .is_none_or(|slot| !seen_pci_slots.contains(slot))
            })
            .collect()
    }
}

fn find_nvidia_hwmon(pci_slot: Option<&str>) -> Option<PathBuf> {
    if let Some(slot) = pci_slot {
        let pci_hwmon = PathBuf::from("/sys/bus/pci/devices")
            .join(slot)
            .join("hwmon");
        if let Some(dir) = first_hwmon_child(&pci_hwmon) {
            return Some(dir);
        }
    }
    find_nvidia_hwmon_in_root(Path::new("/sys/class/hwmon"), pci_slot)
}

fn first_hwmon_child(parent: &Path) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(parent)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs.into_iter().next()
}

fn find_nvidia_hwmon_in_root(hwmon_root: &Path, pci_slot: Option<&str>) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(hwmon_root)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();

    // First pass: exact PCI slot match via device/uevent.
    if let Some(slot) = pci_slot {
        let slot_lower = slot.to_ascii_lowercase();
        for dir in &dirs {
            if let Ok(uevent) = fs::read_to_string(dir.join("device/uevent")) {
                if uevent.lines().any(|line| {
                    line.strip_prefix("PCI_SLOT_NAME=")
                        .is_some_and(|v| v.trim().to_ascii_lowercase() == slot_lower)
                }) {
                    return Some(dir.clone());
                }
            }
        }
    }

    // Second pass: hwmon name matching nvidia/nouveau with power or fan files.
    for dir in dirs {
        let name = fs::read_to_string(dir.join("name"))
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if (name.contains("nvidia") || name.contains("nouveau"))
            && (dir.join("power1_input").exists()
                || dir.join("power1_average").exists()
                || dir.join("fan1_input").exists())
        {
            return Some(dir);
        }
    }
    None
}

fn read_hwmon_power_fallback(hwmon_dir: Option<&Path>) -> Option<MetricValue<f64>> {
    let hw = hwmon_dir?;
    for file in ["power1_input", "power1_average"] {
        let path = hw.join(file);
        if path.exists() {
            let val = read_hwmon_microwatts_to_watts(&path);
            if val.is_available() {
                return Some(val);
            }
        }
    }
    None
}

fn read_hwmon_power_cap_fallback(hwmon_dir: Option<&Path>) -> Option<MetricValue<f64>> {
    let path = hwmon_dir?.join("power1_cap");
    if path.exists() {
        let val = read_hwmon_microwatts_to_watts(&path);
        if val.is_available() {
            return Some(val);
        }
    }
    None
}

fn read_hwmon_fan_rpm_fallback(hwmon_dir: Option<&Path>) -> Option<MetricValue<u32>> {
    read_hwmon_u32_opt(hwmon_dir, "fan1_input")
}

fn read_hwmon_u32_opt(hwmon_dir: Option<&Path>, file: &str) -> Option<MetricValue<u32>> {
    let path = hwmon_dir?.join(file);
    let raw = fs::read_to_string(path).ok()?;
    let val = raw.trim().parse::<u32>().ok()?;
    Some(MetricValue::Available(val))
}

fn read_hwmon_microwatts_opt(hwmon_dir: Option<&Path>, file: &str) -> Option<MetricValue<f64>> {
    let path = hwmon_dir?.join(file);
    if path.exists() {
        let val = read_hwmon_microwatts_to_watts(&path);
        if val.is_available() {
            return Some(val);
        }
    }
    None
}

fn map_nvml_error<T>(err: &NvmlError) -> MetricValue<T> {
    match err {
        NvmlError::NotSupported => MetricValue::Unsupported("Not supported by GPU/driver".into()),
        NvmlError::NoPermission => MetricValue::PermissionError("NVML permission denied".into()),
        _ => MetricValue::Unavailable(err.to_string()),
    }
}

/// NVML often pads PCI domain to 8 hex digits (e.g., "00000000:01:00.0"),
/// whereas Linux sysfs uses 4 hex digits ("0000:01:00.0").
fn normalize_nvml_pci_bus_id(bus_id: &str) -> String {
    let trimmed = bus_id.trim().to_ascii_lowercase();
    if let Some((domain, rest)) = trimmed.split_once(':') {
        if domain.len() > 4 {
            let short_domain = &domain[domain.len() - 4..];
            return format!("{short_domain}:{rest}");
        }
    }
    trimmed
}

#[cfg(test)]
mod tests {
    use super::normalize_nvml_pci_bus_id;

    #[test]
    fn normalizes_nvml_eight_digit_pci_domain() {
        assert_eq!(
            normalize_nvml_pci_bus_id("00000000:01:00.0"),
            "0000:01:00.0"
        );
        assert_eq!(normalize_nvml_pci_bus_id("0000:2D:00.0"), "0000:2d:00.0");
    }

    #[test]
    fn reads_nvidia_hwmon_power_fallback() {
        let dir = std::env::temp_dir().join("voltix_test_nv_hwmon");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("power1_average"), "142500000\n").unwrap();
        let val = super::read_hwmon_power_fallback(Some(&dir)).unwrap();
        assert_eq!(val.copied(), Some(142.5));
        std::fs::write(dir.join("power1_input"), "165000000\n").unwrap();
        let val2 = super::read_hwmon_power_fallback(Some(&dir)).unwrap();
        assert_eq!(val2.copied(), Some(165.0));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
