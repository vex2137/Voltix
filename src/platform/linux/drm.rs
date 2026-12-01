use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::models::metrics::MetricValue;
use crate::models::telemetry::{GpuTelemetry, GpuVendor};
use crate::monitoring::gpu::GpuProvider;
use crate::platform::linux::hwmon::{
    read_hwmon_microwatts_to_watts, read_hwmon_millidegrees_celsius,
};

#[derive(Debug, Clone)]
struct DiscoveredDrmCard {
    card_name: String,
    device_dir: PathBuf,
    hwmon_dir: Option<PathBuf>,
    vendor: GpuVendor,
    vendor_name: String,
    display_name: String,
    driver_name: Option<String>,
    pci_slot: Option<String>,
}

#[derive(Default)]
pub struct LinuxDrmProvider {
    cards: Vec<DiscoveredDrmCard>,
    discovered: bool,
    energy_prev: HashMap<String, (u64, Instant)>,
}

impl LinuxDrmProvider {
    pub fn new() -> Self {
        Self::default()
    }

    fn ensure_discovered(&mut self) {
        if self.discovered {
            return;
        }
        self.discovered = true;
        self.cards = discover_drm_cards(Path::new("/sys/class/drm"));
    }

    pub fn collect(&mut self, exclude_pci_slots: &HashSet<String>) -> Vec<GpuTelemetry> {
        self.ensure_discovered();
        let now = Instant::now();

        self.cards
            .iter()
            .filter(|card| {
                if let Some(slot) = &card.pci_slot {
                    !exclude_pci_slots.contains(slot)
                } else {
                    true
                }
            })
            .map(|card| read_card_telemetry(card, &mut self.energy_prev, now))
            .collect()
    }
}

impl GpuProvider for LinuxDrmProvider {
    fn name(&self) -> &'static str {
        "linux-drm"
    }

    fn collect(&mut self, seen_pci_slots: &HashSet<String>) -> Vec<GpuTelemetry> {
        LinuxDrmProvider::collect(self, seen_pci_slots)
    }
}

fn discover_drm_cards(drm_root: &Path) -> Vec<DiscoveredDrmCard> {
    let Ok(entries) = fs::read_dir(drm_root) else {
        return Vec::new();
    };

    let mut card_dirs: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            // Match card0, card1, ... and skip connector entries like card0-DP-1
            if let Some(suffix) = name.strip_prefix("card") {
                if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
                    return Some((name, e.path()));
                }
            }
            None
        })
        .collect();

    card_dirs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut cards = Vec::new();
    for (card_name, card_path) in card_dirs {
        let device_dir = card_path.join("device");
        if !device_dir.exists() {
            continue;
        }

        let vendor_id = read_trimmed(&device_dir.join("vendor")).unwrap_or_default();
        let device_id = read_trimmed(&device_dir.join("device")).unwrap_or_default();
        let uevent = fs::read_to_string(device_dir.join("uevent")).unwrap_or_default();
        let (driver_name, pci_slot) = parse_uevent(&uevent);

        let (vendor, vendor_name) = match vendor_id.to_ascii_lowercase().as_str() {
            "0x1002" => (GpuVendor::Amd, "AMD".to_string()),
            "0x8086" => (GpuVendor::Intel, "Intel".to_string()),
            "0x10de" => (GpuVendor::Nvidia, "NVIDIA".to_string()),
            _ => (GpuVendor::Other, "Unknown".to_string()),
        };

        // Resolve PCI device marketing name from system pci.ids once at discovery if available.
        let pci_name = lookup_pci_device_name(&vendor_id, &device_id);
        let display_name = match pci_name {
            Some(name) => format!("{vendor_name} {name}"),
            None if !vendor_id.is_empty() && !device_id.is_empty() => {
                format!(
                    "{vendor_name} GPU [{}:{}]",
                    vendor_id.trim_start_matches("0x"),
                    device_id.trim_start_matches("0x")
                )
            }
            None => format!("{vendor_name} GPU ({card_name})"),
        };

        let hwmon_dir = find_first_hwmon(&device_dir.join("hwmon"));

        cards.push(DiscoveredDrmCard {
            card_name,
            device_dir,
            hwmon_dir,
            vendor,
            vendor_name,
            display_name,
            driver_name,
            pci_slot,
        });
    }

    cards
}

fn read_card_telemetry(
    card: &DiscoveredDrmCard,
    energy_prev: &mut HashMap<String, (u64, Instant)>,
    now: Instant,
) -> GpuTelemetry {
    let driver_version = match &card.driver_name {
        Some(d) => MetricValue::Available(d.clone()),
        None => MetricValue::Unavailable("Kernel driver unknown".to_string()),
    };

    match card.vendor {
        GpuVendor::Amd => read_amd_telemetry(card, driver_version),
        GpuVendor::Intel => read_intel_telemetry(card, driver_version, energy_prev, now),
        _ => {
            let (power_draw_watts, power_limit_watts) = read_hwmon_power(card.hwmon_dir.as_deref());
            GpuTelemetry {
                id: format!("drm:{}", card.card_name),
                name: card.display_name.clone(),
                vendor: card.vendor,
                vendor_name: card.vendor_name.clone(),
                pci_slot: card.pci_slot.clone(),
                driver_version,
                utilization_percent: MetricValue::Unsupported(
                    "Sysfs telemetry unavailable for this adapter".into(),
                ),
                vram_total_bytes: MetricValue::Unsupported("Not exposed via DRM sysfs".into()),
                vram_used_bytes: MetricValue::Unsupported("Not exposed via DRM sysfs".into()),
                vram_free_bytes: MetricValue::Unsupported("Not exposed via DRM sysfs".into()),
                vram_utilization_percent: MetricValue::Unsupported(
                    "Not exposed via DRM sysfs".into(),
                ),
                temperature_celsius: read_hwmon_temp(card.hwmon_dir.as_deref()),
                hotspot_temperature_celsius: read_hwmon_hotspot_temp(card.hwmon_dir.as_deref()),
                core_clock_mhz: MetricValue::Unsupported("Not exposed via DRM sysfs".into()),
                memory_clock_mhz: MetricValue::Unsupported("Not exposed via DRM sysfs".into()),
                power_draw_watts,
                power_limit_watts,
                power_limit_min_watts: read_hwmon_power_file(
                    card.hwmon_dir.as_deref(),
                    "power1_cap_min",
                ),
                power_limit_max_watts: read_hwmon_power_file(
                    card.hwmon_dir.as_deref(),
                    "power1_cap_max",
                ),
                voltage_mv: read_hwmon_voltage_mv(card.hwmon_dir.as_deref()),
                fan_rpm: read_hwmon_fan_rpm(card.hwmon_dir.as_deref()),
                fan_speed_percent: read_hwmon_fan_percent(card.hwmon_dir.as_deref()),
                pcie_link: read_pcie_link_sysfs(&card.device_dir),
            }
        }
    }
}

fn read_amd_telemetry(
    card: &DiscoveredDrmCard,
    driver_version: MetricValue<String>,
) -> GpuTelemetry {
    let utilization_percent = read_u64_sysfs(&card.device_dir.join("gpu_busy_percent"))
        .map(|v| (*v as f64).clamp(0.0, 100.0));

    let vram_total_bytes = read_u64_sysfs(&card.device_dir.join("mem_info_vram_total"));
    let vram_used_bytes = read_u64_sysfs(&card.device_dir.join("mem_info_vram_used"));

    let (vram_free_bytes, vram_utilization_percent) =
        compute_vram_derived(&vram_total_bytes, &vram_used_bytes);

    let temperature_celsius = read_hwmon_temp(card.hwmon_dir.as_deref());
    let hotspot_temperature_celsius = read_hwmon_hotspot_temp(card.hwmon_dir.as_deref());
    let (power_draw_watts, power_limit_watts) = read_hwmon_power(card.hwmon_dir.as_deref());

    let core_clock_mhz = read_amd_active_dpm_clock(&card.device_dir.join("pp_dpm_sclk"))
        .or_else_freq(card.hwmon_dir.as_deref(), "freq1_input");
    let memory_clock_mhz = read_amd_active_dpm_clock(&card.device_dir.join("pp_dpm_mclk"))
        .or_else_freq(card.hwmon_dir.as_deref(), "freq2_input");

    let fan_rpm = read_hwmon_fan_rpm(card.hwmon_dir.as_deref());
    let fan_speed_percent = read_hwmon_fan_percent(card.hwmon_dir.as_deref());
    let pcie_link = read_pcie_link_sysfs(&card.device_dir);

    GpuTelemetry {
        id: format!("drm:{}", card.card_name),
        name: card.display_name.clone(),
        vendor: GpuVendor::Amd,
        vendor_name: "AMD".to_string(),
        pci_slot: card.pci_slot.clone(),
        driver_version,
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
        power_limit_min_watts: read_hwmon_power_file(card.hwmon_dir.as_deref(), "power1_cap_min"),
        power_limit_max_watts: read_hwmon_power_file(card.hwmon_dir.as_deref(), "power1_cap_max"),
        voltage_mv: read_hwmon_voltage_mv(card.hwmon_dir.as_deref()),
        fan_rpm,
        fan_speed_percent,
        pcie_link,
    }
}

fn read_intel_telemetry(
    card: &DiscoveredDrmCard,
    driver_version: MetricValue<String>,
    energy_prev: &mut HashMap<String, (u64, Instant)>,
    now: Instant,
) -> GpuTelemetry {
    // Support both i915 (`gt/gt0/rps_act_freq_mhz`, `gt_act_freq_mhz`, `gt_cur_freq_mhz`)
    // and xe (`tile0/gt0/freq0/act_freq`, `tile0/gt0/freq0/cur_freq`).
    let card_dir = card.device_dir.parent().unwrap_or(&card.device_dir);
    let clock_candidates = [
        card_dir.join("gt/gt0/rps_act_freq_mhz"),
        card_dir.join("gt_act_freq_mhz"),
        card_dir.join("gt_cur_freq_mhz"),
        card.device_dir.join("tile0/gt0/freq0/act_freq"),
        card.device_dir.join("tile0/gt0/freq0/cur_freq"),
    ];
    let core_clock_mhz = clock_candidates
        .iter()
        .find(|p| p.exists())
        .map(|p| read_u64_sysfs(p).map(|v| *v as u32))
        .unwrap_or_else(|| MetricValue::Unsupported("Intel GPU clock sysfs not exposed".into()));

    let temperature_celsius = read_hwmon_temp(card.hwmon_dir.as_deref());
    let hotspot_temperature_celsius = read_hwmon_hotspot_temp(card.hwmon_dir.as_deref());

    let (mut power_draw_watts, power_limit_watts) = read_hwmon_power(card.hwmon_dir.as_deref());
    if !power_draw_watts.is_available() {
        if let Some(hw) = card.hwmon_dir.as_deref() {
            let energy_path = hw.join("energy1_input");
            if energy_path.exists() {
                if let MetricValue::Available(energy_uj) = read_u64_sysfs(&energy_path) {
                    if let Some((prev_uj, prev_at)) = energy_prev.get(&card.card_name).copied() {
                        let dt = now.duration_since(prev_at).as_secs_f64();
                        if let Some(watts) = energy_uj_delta_to_watts(prev_uj, energy_uj, dt) {
                            power_draw_watts = MetricValue::Available(watts);
                        }
                    }
                    energy_prev.insert(card.card_name.clone(), (energy_uj, now));
                }
            }
        }
    }

    let (vram_total_bytes, vram_used_bytes) = read_intel_memory_sysfs(&card.device_dir);
    let (vram_free_bytes, vram_utilization_percent) =
        compute_vram_derived(&vram_total_bytes, &vram_used_bytes);

    let fan_rpm = read_hwmon_fan_rpm(card.hwmon_dir.as_deref());
    let fan_speed_percent = read_hwmon_fan_percent(card.hwmon_dir.as_deref());
    let pcie_link = read_pcie_link_sysfs(&card.device_dir);

    GpuTelemetry {
        id: format!("drm:{}", card.card_name),
        name: card.display_name.clone(),
        vendor: GpuVendor::Intel,
        vendor_name: "Intel".to_string(),
        pci_slot: card.pci_slot.clone(),
        driver_version,
        utilization_percent: MetricValue::Unsupported(
            "Unprivileged GPU busy % requires PMU/xe telemetry".into(),
        ),
        vram_total_bytes,
        vram_used_bytes,
        vram_free_bytes,
        vram_utilization_percent,
        temperature_celsius,
        hotspot_temperature_celsius,
        core_clock_mhz,
        memory_clock_mhz: MetricValue::Unsupported("Not exposed by Intel DRM sysfs".into()),
        power_draw_watts,
        power_limit_watts,
        power_limit_min_watts: read_hwmon_power_file(card.hwmon_dir.as_deref(), "power1_cap_min"),
        power_limit_max_watts: read_hwmon_power_file(card.hwmon_dir.as_deref(), "power1_cap_max"),
        voltage_mv: read_hwmon_voltage_mv(card.hwmon_dir.as_deref()),
        fan_rpm,
        fan_speed_percent,
        pcie_link,
    }
}

fn compute_vram_derived(
    total: &MetricValue<u64>,
    used: &MetricValue<u64>,
) -> (MetricValue<u64>, MetricValue<f64>) {
    match (total, used) {
        (MetricValue::Available(total), MetricValue::Available(used)) if *total > 0 => (
            MetricValue::Available(total.saturating_sub(*used)),
            MetricValue::Available((*used as f64 / *total as f64) * 100.0),
        ),
        (MetricValue::Available(0), _) => (
            MetricValue::Unavailable("Reported total VRAM is zero".into()),
            MetricValue::Unavailable("Reported total VRAM is zero".into()),
        ),
        _ => (
            MetricValue::Unsupported("VRAM counters unavailable".into()),
            MetricValue::Unsupported("VRAM counters unavailable".into()),
        ),
    }
}

fn read_intel_memory_sysfs(device_dir: &Path) -> (MetricValue<u64>, MetricValue<u64>) {
    let pairs = [
        ("mem_info_vram_total", "mem_info_vram_used"),
        ("lmem_total_bytes", "lmem_used_bytes"),
        ("mem_info_gtt_total", "mem_info_gtt_used"),
    ];
    for (total_file, used_file) in pairs {
        let total_path = device_dir.join(total_file);
        let used_path = device_dir.join(used_file);
        if total_path.exists() && used_path.exists() {
            return (read_u64_sysfs(&total_path), read_u64_sysfs(&used_path));
        }
    }
    (
        MetricValue::Unsupported("Shared system memory / not exposed".into()),
        MetricValue::Unsupported("Shared system memory / not exposed".into()),
    )
}

pub fn energy_uj_delta_to_watts(prev_uj: u64, curr_uj: u64, seconds: f64) -> Option<f64> {
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    let delta_uj = curr_uj.checked_sub(prev_uj)?;
    Some((delta_uj as f64) / (seconds * 1_000_000.0))
}

fn read_hwmon_power_file(hwmon_dir: Option<&Path>, file: &str) -> MetricValue<f64> {
    let Some(hw) = hwmon_dir else {
        return MetricValue::Unsupported("No GPU hwmon interface".into());
    };
    let path = hw.join(file);
    if path.exists() {
        read_hwmon_microwatts_to_watts(&path)
    } else {
        MetricValue::Unsupported(format!("{file} not exposed"))
    }
}

fn read_hwmon_voltage_mv(hwmon_dir: Option<&Path>) -> MetricValue<u32> {
    let Some(hw) = hwmon_dir else {
        return MetricValue::Unsupported("No GPU hwmon interface".into());
    };
    let path = hw.join("in0_input");
    if path.exists() {
        read_u64_sysfs(&path).map(|mv| *mv as u32)
    } else {
        MetricValue::Unsupported("GPU voltage sensor not exposed".into())
    }
}

fn read_hwmon_power(hwmon_dir: Option<&Path>) -> (MetricValue<f64>, MetricValue<f64>) {
    match hwmon_dir {
        Some(hw) => {
            let draw = if hw.join("power1_average").exists() {
                read_hwmon_microwatts_to_watts(&hw.join("power1_average"))
            } else if hw.join("power1_input").exists() {
                read_hwmon_microwatts_to_watts(&hw.join("power1_input"))
            } else {
                MetricValue::Unsupported("Power telemetry not exposed".into())
            };
            let limit = if hw.join("power1_cap").exists() {
                read_hwmon_microwatts_to_watts(&hw.join("power1_cap"))
            } else {
                MetricValue::Unsupported("Power limit not exposed".into())
            };
            (draw, limit)
        }
        None => (
            MetricValue::Unsupported("No GPU hwmon interface".into()),
            MetricValue::Unsupported("No GPU hwmon interface".into()),
        ),
    }
}

trait ClockFallbackExt {
    fn or_else_freq(self, hwmon_dir: Option<&Path>, file: &str) -> MetricValue<u32>;
}

impl ClockFallbackExt for MetricValue<u32> {
    fn or_else_freq(self, hwmon_dir: Option<&Path>, file: &str) -> MetricValue<u32> {
        if self.is_available() {
            return self;
        }
        if let Some(hw) = hwmon_dir {
            let p = hw.join(file);
            if p.exists() {
                return read_u64_sysfs(&p).map(|hz| (*hz / 1_000_000) as u32);
            }
        }
        self
    }
}

fn read_amd_active_dpm_clock(path: &Path) -> MetricValue<u32> {
    match fs::read_to_string(path) {
        Ok(content) => parse_active_dpm_mhz(&content)
            .map(MetricValue::Available)
            .unwrap_or_else(|| MetricValue::Unavailable("No active DPM clock state".into())),
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            MetricValue::PermissionError(format!("Permission denied: {}", path.display()))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            MetricValue::Unsupported("DPM clock table not exposed".into())
        }
        Err(err) => MetricValue::Unavailable(err.to_string()),
    }
}

pub fn parse_active_dpm_mhz(content: &str) -> Option<u32> {
    for line in content.lines() {
        let trimmed = line.trim();
        if !trimmed.ends_with('*') {
            continue;
        }
        for token in trimmed.split_whitespace() {
            if let Some(mhz_str) = token
                .strip_suffix("Mhz")
                .or_else(|| token.strip_suffix("MHz"))
            {
                if let Ok(mhz) = mhz_str.parse::<u32>() {
                    return Some(mhz);
                }
            }
        }
    }
    None
}

fn read_hwmon_fan_rpm(hwmon_dir: Option<&Path>) -> MetricValue<u32> {
    let Some(hw) = hwmon_dir else {
        return MetricValue::Unsupported("No GPU hwmon interface".into());
    };
    let fan_path = hw.join("fan1_input");
    if fan_path.exists() {
        return read_u64_sysfs(&fan_path).map(|rpm| *rpm as u32);
    }
    MetricValue::Unsupported("Fan RPM sensor not exposed".into())
}

fn read_hwmon_fan_percent(hwmon_dir: Option<&Path>) -> MetricValue<u32> {
    let Some(hw) = hwmon_dir else {
        return MetricValue::Unsupported("No GPU hwmon interface".into());
    };
    let pwm_path = hw.join("pwm1");
    if pwm_path.exists() {
        return read_u64_sysfs(&pwm_path)
            .map(|pwm| (((*pwm as f64) / 255.0) * 100.0).round().clamp(0.0, 100.0) as u32);
    }
    let fan_input = hw.join("fan1_input");
    let fan_max = hw.join("fan1_max");
    if fan_input.exists() && fan_max.exists() {
        if let (MetricValue::Available(rpm), MetricValue::Available(max_rpm)) =
            (read_u64_sysfs(&fan_input), read_u64_sysfs(&fan_max))
        {
            if max_rpm > 0 {
                return MetricValue::Available(
                    ((rpm as f64 / max_rpm as f64) * 100.0)
                        .round()
                        .clamp(0.0, 100.0) as u32,
                );
            }
        }
    }
    MetricValue::Unsupported("Fan sensor not exposed".into())
}

fn read_hwmon_temp(hwmon_dir: Option<&Path>) -> MetricValue<f64> {
    let Some(hw) = hwmon_dir else {
        return MetricValue::Unsupported("No GPU hwmon interface".into());
    };
    let temp_path = hw.join("temp1_input");
    if temp_path.exists() {
        read_hwmon_millidegrees_celsius(&temp_path)
    } else {
        MetricValue::Unsupported("Temperature sensor not exposed".into())
    }
}

fn read_hwmon_hotspot_temp(hwmon_dir: Option<&Path>) -> MetricValue<f64> {
    let Some(hw) = hwmon_dir else {
        return MetricValue::Unsupported("No GPU hwmon interface".into());
    };
    // Prefer an explicitly labeled junction/hotspot sensor when present.
    for idx in 1..=6 {
        let label_path = hw.join(format!("temp{idx}_label"));
        if let Some(label) = read_trimmed(&label_path) {
            let lower = label.to_ascii_lowercase();
            if lower.contains("junction") || lower.contains("hotspot") {
                let input_path = hw.join(format!("temp{idx}_input"));
                if input_path.exists() {
                    return read_hwmon_millidegrees_celsius(&input_path);
                }
            }
        }
    }
    let temp2_path = hw.join("temp2_input");
    if temp2_path.exists() {
        read_hwmon_millidegrees_celsius(&temp2_path)
    } else {
        MetricValue::Unsupported("Hotspot temperature sensor not exposed".into())
    }
}

pub(crate) fn read_pcie_link_sysfs(device_dir: &Path) -> MetricValue<String> {
    let speed = read_trimmed(&device_dir.join("current_link_speed"));
    let width = read_trimmed(&device_dir.join("current_link_width"));
    match format_pcie_link(speed.as_deref(), width.as_deref()) {
        Some(link) => MetricValue::Available(link),
        None => MetricValue::Unsupported("PCIe link info not exposed".into()),
    }
}

pub fn format_pcie_link(speed: Option<&str>, width: Option<&str>) -> Option<String> {
    let speed_raw = speed?.trim();
    let width_raw = width?.trim();
    if speed_raw.is_empty()
        || width_raw.is_empty()
        || speed_raw.eq_ignore_ascii_case("unknown")
        || width_raw == "0"
    {
        return None;
    }
    let gen_label = match speed_raw.split_whitespace().next().unwrap_or("") {
        "2.5" => Some("PCIe Gen1"),
        "5.0" => Some("PCIe Gen2"),
        "8.0" => Some("PCIe Gen3"),
        "16.0" => Some("PCIe Gen4"),
        "32.0" => Some("PCIe Gen5"),
        "64.0" => Some("PCIe Gen6"),
        _ => None,
    };
    match gen_label {
        Some(gen_str) => Some(format!("{gen_str} x{width_raw}")),
        None => Some(format!("{speed_raw} x{width_raw}")),
    }
}

fn find_first_hwmon(hwmon_parent: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(hwmon_parent).ok()?;
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs.into_iter().next()
}

fn read_u64_sysfs(path: &Path) -> MetricValue<u64> {
    match fs::read_to_string(path) {
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(v) => MetricValue::Available(v),
            Err(err) => MetricValue::Unavailable(format!("Malformed sysfs integer: {err}")),
        },
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            MetricValue::PermissionError(format!("Permission denied: {}", path.display()))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            MetricValue::Unsupported(format!("Not exposed: {}", path.display()))
        }
        Err(err) => MetricValue::Unavailable(err.to_string()),
    }
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn parse_uevent(content: &str) -> (Option<String>, Option<String>) {
    let mut driver = None;
    let mut slot = None;
    for line in content.lines() {
        if let Some(val) = line.strip_prefix("DRIVER=") {
            driver = Some(val.trim().to_string());
        } else if let Some(val) = line.strip_prefix("PCI_SLOT_NAME=") {
            slot = Some(val.trim().to_ascii_lowercase());
        }
    }
    (driver, slot)
}

fn lookup_pci_device_name(vendor_hex: &str, device_hex: &str) -> Option<String> {
    let v_target = vendor_hex
        .trim()
        .trim_start_matches("0x")
        .to_ascii_lowercase();
    let d_target = device_hex
        .trim()
        .trim_start_matches("0x")
        .to_ascii_lowercase();
    if v_target.is_empty() || d_target.is_empty() {
        return None;
    }

    let pci_ids_paths = [
        "/usr/share/hwdata/pci.ids",
        "/usr/share/misc/pci.ids",
        "/usr/share/pci.ids",
    ];

    let content = pci_ids_paths
        .iter()
        .find_map(|p| fs::read_to_string(p).ok())?;

    let mut in_vendor = false;
    for line in content.lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        if !line.starts_with('\t') {
            in_vendor = line.starts_with(&v_target)
                && line
                    .as_bytes()
                    .get(v_target.len())
                    .is_some_and(|b| *b == b' ');
        } else if in_vendor && !line.starts_with("\t\t") {
            let rest = &line[1..];
            if let Some(after) = rest.strip_prefix(&d_target) {
                if let Some(name) = after.strip_prefix("  ") {
                    return Some(name.trim().to_string());
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_amd_active_dpm_clock() {
        let sample = "\
0: 300Mhz
1: 1450Mhz *
2: 2400Mhz
";
        assert_eq!(parse_active_dpm_mhz(sample), Some(1450));
    }

    #[test]
    fn parses_uevent_driver_and_pci_slot() {
        let sample = "DRIVER=amdgpu\nPCI_CLASS=30000\nPCI_SLOT_NAME=0000:03:00.0\n";
        let (driver, slot) = parse_uevent(sample);
        assert_eq!(driver.as_deref(), Some("amdgpu"));
        assert_eq!(slot.as_deref(), Some("0000:03:00.0"));
    }

    #[test]
    fn computes_intel_energy_delta_watts() {
        // 30_000_000 uJ over 2.0s == 15.0 W
        assert_eq!(
            energy_uj_delta_to_watts(10_000_000, 40_000_000, 2.0),
            Some(15.0)
        );
        assert_eq!(energy_uj_delta_to_watts(40_000_000, 10_000_000, 2.0), None);
        assert_eq!(energy_uj_delta_to_watts(10, 20, 0.0), None);
    }

    #[test]
    fn formats_pcie_link_speed_and_width() {
        assert_eq!(
            format_pcie_link(Some("16.0 GT/s PCIe"), Some("16")),
            Some("PCIe Gen4 x16".into())
        );
        assert_eq!(
            format_pcie_link(Some("32.0 GT/s PCIe"), Some("8")),
            Some("PCIe Gen5 x8".into())
        );
        assert_eq!(format_pcie_link(Some("Unknown"), Some("16")), None);
        assert_eq!(format_pcie_link(Some("16.0 GT/s PCIe"), Some("0")), None);
    }
}
