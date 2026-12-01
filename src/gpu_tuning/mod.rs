//! Privilege-separated GPU tuning protocol, strict hardware bounds validation,
//! fan-curve evaluation, profile persistence, and guarded Auto-UV/Auto-OC logic.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::models::telemetry::GpuVendor;

pub const DEFAULT_SOCKET_PATH: &str = "/run/voltixd.sock";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuTuningLimits {
    pub gpu_id: String,
    pub vendor: String,
    pub supports_power_limit: bool,
    pub power_min_w: f64,
    pub power_max_w: f64,
    pub power_default_w: f64,
    pub supports_clock_offsets: bool,
    pub core_offset_min_mhz: i32,
    pub core_offset_max_mhz: i32,
    pub mem_offset_min_mhz: i32,
    pub mem_offset_max_mhz: i32,
    pub supports_voltage_offset: bool,
    pub voltage_offset_min_mv: i32,
    pub voltage_offset_max_mv: i32,
    pub supports_fan_curve: bool,
}

impl GpuTuningLimits {
    pub fn conservative_default(gpu_id: impl Into<String>, vendor: GpuVendor) -> Self {
        let (vendor_str, supports_vo) = match vendor {
            GpuVendor::Amd => ("AMD", true),
            GpuVendor::Nvidia => ("NVIDIA", false),
            GpuVendor::Intel => ("Intel", false),
            GpuVendor::Other => ("Other", false),
        };
        Self {
            gpu_id: gpu_id.into(),
            vendor: vendor_str.to_string(),
            supports_power_limit: matches!(vendor, GpuVendor::Amd | GpuVendor::Nvidia),
            power_min_w: 50.0,
            power_max_w: 350.0,
            power_default_w: 200.0,
            supports_clock_offsets: matches!(vendor, GpuVendor::Amd | GpuVendor::Nvidia),
            core_offset_min_mhz: -300,
            core_offset_max_mhz: 250,
            mem_offset_min_mhz: -500,
            mem_offset_max_mhz: 1000,
            supports_voltage_offset: supports_vo,
            voltage_offset_min_mv: -150,
            voltage_offset_max_mv: 50,
            supports_fan_curve: matches!(vendor, GpuVendor::Amd | GpuVendor::Nvidia),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanCurvePoint {
    pub temp_c: u32,
    pub pwm_percent: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanCurveConfig {
    pub enabled: bool,
    pub hysteresis_c: u32,
    pub points: Vec<FanCurvePoint>,
}

impl Default for FanCurveConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            hysteresis_c: 3,
            points: vec![
                FanCurvePoint {
                    temp_c: 40,
                    pwm_percent: 30,
                },
                FanCurvePoint {
                    temp_c: 55,
                    pwm_percent: 50,
                },
                FanCurvePoint {
                    temp_c: 70,
                    pwm_percent: 75,
                },
                FanCurvePoint {
                    temp_c: 82,
                    pwm_percent: 100,
                },
            ],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VfCurvePoint {
    pub voltage_mv: u32,
    pub clock_mhz: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VfCurveConfig {
    pub enabled: bool,
    pub points: Vec<VfCurvePoint>,
}

impl Default for VfCurveConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            points: vec![
                VfCurvePoint {
                    voltage_mv: 850,
                    clock_mhz: 1600,
                },
                VfCurvePoint {
                    voltage_mv: 950,
                    clock_mhz: 2100,
                },
                VfCurvePoint {
                    voltage_mv: 1050,
                    clock_mhz: 2550,
                },
            ],
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GpuTuningProfile {
    pub gpu_id: String,
    pub power_limit_w: Option<f64>,
    pub core_clock_offset_mhz: Option<i32>,
    pub mem_clock_offset_mhz: Option<i32>,
    pub locked_core_min_mhz: Option<u32>,
    pub locked_core_max_mhz: Option<u32>,
    pub voltage_offset_mv: Option<i32>,
    pub fan_curve: Option<FanCurveConfig>,
    #[serde(default)]
    pub vf_curve: Option<VfCurveConfig>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AutoTuneMode {
    Undervolt,
    Overclock,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutoTuneConfig {
    pub mode: AutoTuneMode,
    pub step_mv: i32,
    pub step_mhz: i32,
    pub max_temp_c: f64,
    pub burst_ms: u64,
    pub max_steps: u32,
}

impl AutoTuneConfig {
    pub fn safe_undervolt() -> Self {
        Self {
            mode: AutoTuneMode::Undervolt,
            step_mv: -10,
            step_mhz: 0,
            max_temp_c: 85.0,
            burst_ms: 1500,
            max_steps: 8,
        }
    }

    pub fn safe_overclock() -> Self {
        Self {
            mode: AutoTuneMode::Overclock,
            step_mv: 0,
            step_mhz: 15,
            max_temp_c: 85.0,
            burst_ms: 1500,
            max_steps: 8,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutoTuneReport {
    pub mode: AutoTuneMode,
    pub steps_tested: u32,
    pub reverted: bool,
    pub reason: String,
    pub confirmed_profile: GpuTuningProfile,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuningValidationError {
    EmptyGpuId,
    PowerLimitOutOfBounds,
    CoreOffsetOutOfBounds,
    MemOffsetOutOfBounds,
    VoltageOffsetOutOfBounds,
    InvalidLockedClockRange,
    InvalidFanCurve(&'static str),
    InvalidVfCurve(&'static str),
}

impl std::fmt::Display for TuningValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyGpuId => write!(f, "GPU identifier cannot be empty"),
            Self::PowerLimitOutOfBounds => write!(f, "Power limit is outside hardware bounds"),
            Self::CoreOffsetOutOfBounds => write!(f, "Core clock offset is outside safe limits"),
            Self::MemOffsetOutOfBounds => write!(f, "Memory clock offset is outside safe limits"),
            Self::VoltageOffsetOutOfBounds => write!(f, "Voltage offset is outside safe limits"),
            Self::InvalidLockedClockRange => write!(f, "Locked core clock min exceeds max"),
            Self::InvalidFanCurve(msg) => write!(f, "Invalid fan curve: {msg}"),
            Self::InvalidVfCurve(msg) => write!(f, "Invalid V/F curve: {msg}"),
        }
    }
}

/// Strictly validates every field of a `GpuTuningProfile` against hardware limits
/// before writing anything to sysfs or NVML.
pub fn validate_profile(
    profile: &GpuTuningProfile,
    limits: &GpuTuningLimits,
) -> Result<(), TuningValidationError> {
    if profile.gpu_id.trim().is_empty() {
        return Err(TuningValidationError::EmptyGpuId);
    }
    if let Some(power_w) = profile.power_limit_w {
        if !power_w.is_finite()
            || !limits.supports_power_limit
            || power_w < limits.power_min_w
            || power_w > limits.power_max_w
        {
            return Err(TuningValidationError::PowerLimitOutOfBounds);
        }
    }
    if let Some(core_mhz) = profile.core_clock_offset_mhz {
        if !limits.supports_clock_offsets
            || core_mhz < limits.core_offset_min_mhz
            || core_mhz > limits.core_offset_max_mhz
        {
            return Err(TuningValidationError::CoreOffsetOutOfBounds);
        }
    }
    if let Some(mem_mhz) = profile.mem_clock_offset_mhz {
        if !limits.supports_clock_offsets
            || mem_mhz < limits.mem_offset_min_mhz
            || mem_mhz > limits.mem_offset_max_mhz
        {
            return Err(TuningValidationError::MemOffsetOutOfBounds);
        }
    }
    if let Some(max_c) = profile.locked_core_max_mhz {
        let min_c = profile.locked_core_min_mhz.unwrap_or(210);
        if min_c == 0 || min_c > max_c || max_c > 5000 {
            return Err(TuningValidationError::InvalidLockedClockRange);
        }
    } else if let Some(min_c) = profile.locked_core_min_mhz {
        if min_c == 0 || min_c > 5000 {
            return Err(TuningValidationError::InvalidLockedClockRange);
        }
    }
    if let Some(vf) = &profile.vf_curve {
        if vf.enabled {
            if vf.points.len() < 2 {
                return Err(TuningValidationError::InvalidVfCurve(
                    "need at least 2 V/F points",
                ));
            }
            for pt in &vf.points {
                if !(500..=1500).contains(&pt.voltage_mv) || !(200..=4500).contains(&pt.clock_mhz) {
                    return Err(TuningValidationError::InvalidVfCurve(
                        "point exceeds voltage or clock bounds",
                    ));
                }
            }
            for win in vf.points.windows(2) {
                if win[0].voltage_mv >= win[1].voltage_mv {
                    return Err(TuningValidationError::InvalidVfCurve(
                        "voltages must strictly increase",
                    ));
                }
                if win[0].clock_mhz > win[1].clock_mhz {
                    return Err(TuningValidationError::InvalidVfCurve(
                        "clocks must be non-decreasing",
                    ));
                }
            }
        }
    }
    if let Some(vo) = profile.voltage_offset_mv {
        if vo != 0
            && (!limits.supports_voltage_offset
                || vo < limits.voltage_offset_min_mv
                || vo > limits.voltage_offset_max_mv)
        {
            return Err(TuningValidationError::VoltageOffsetOutOfBounds);
        }
    }
    if let Some(curve) = &profile.fan_curve {
        if curve.hysteresis_c > 15 {
            return Err(TuningValidationError::InvalidFanCurve(
                "hysteresis exceeds 15 C",
            ));
        }
        if curve.enabled {
            if !limits.supports_fan_curve {
                return Err(TuningValidationError::InvalidFanCurve(
                    "fan control unsupported",
                ));
            }
            if curve.points.len() < 2 {
                return Err(TuningValidationError::InvalidFanCurve(
                    "need at least 2 points",
                ));
            }
            for win in curve.points.windows(2) {
                if win[0].temp_c >= win[1].temp_c {
                    return Err(TuningValidationError::InvalidFanCurve(
                        "temperatures must strictly increase",
                    ));
                }
            }
            if curve
                .points
                .iter()
                .any(|p| p.temp_c > 110 || p.pwm_percent > 100)
            {
                return Err(TuningValidationError::InvalidFanCurve(
                    "point exceeds temperature or PWM bounds",
                ));
            }
        }
    }
    Ok(())
}

/// Evaluates a piecewise-linear temperature-to-PWM% fan curve with hysteresis.
pub fn evaluate_fan_curve(
    curve: &FanCurveConfig,
    temp_c: f64,
    last_eval_temp_c: Option<f64>,
    last_pwm_percent: Option<u32>,
) -> u32 {
    if curve.points.is_empty() {
        return 50;
    }
    if let (Some(prev_t), Some(prev_pwm)) = (last_eval_temp_c, last_pwm_percent) {
        // Apply hysteresis only when cooling down so temperature spikes react immediately.
        if temp_c < prev_t && (prev_t - temp_c) < curve.hysteresis_c as f64 {
            return prev_pwm.min(100);
        }
    }
    let first = curve.points[0];
    if temp_c <= first.temp_c as f64 {
        return first.pwm_percent.min(100);
    }
    let last = *curve.points.last().unwrap();
    if temp_c >= last.temp_c as f64 {
        return last.pwm_percent.min(100);
    }
    for win in curve.points.windows(2) {
        let (a, b) = (win[0], win[1]);
        if temp_c >= a.temp_c as f64 && temp_c <= b.temp_c as f64 {
            let span = (b.temp_c - a.temp_c).max(1) as f64;
            let t = (temp_c - a.temp_c as f64) / span;
            let interpolated =
                a.pwm_percent as f64 + t * (b.pwm_percent as f64 - a.pwm_percent as f64);
            return interpolated.round().clamp(0.0, 100.0) as u32;
        }
    }
    last.pwm_percent.min(100)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AmdOverdriveTable {
    pub sclk_min_mhz: Option<u32>,
    pub sclk_max_mhz: Option<u32>,
    pub mclk_max_mhz: Option<u32>,
    pub vo_min_mv: Option<i32>,
    pub vo_max_mv: Option<i32>,
}

/// Parses AMD `pp_od_clk_voltage` `OD_RANGE:` limits cleanly.
pub fn parse_amd_od_clk_voltage(content: &str) -> AmdOverdriveTable {
    let mut table = AmdOverdriveTable::default();
    let mut in_range = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.ends_with(':') {
            in_range = trimmed.eq_ignore_ascii_case("OD_RANGE:");
            continue;
        }
        if !in_range {
            continue;
        }
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        if tokens.len() < 3 {
            continue;
        }
        let parse_mhz = |s: &str| {
            s.trim_end_matches("Mhz")
                .trim_end_matches("MHz")
                .parse::<u32>()
                .ok()
        };
        let parse_mv = |s: &str| {
            s.trim_end_matches("mV")
                .trim_end_matches("mv")
                .parse::<i32>()
                .ok()
        };
        match tokens[0] {
            "SCLK:" => {
                table.sclk_min_mhz = parse_mhz(tokens[1]);
                table.sclk_max_mhz = parse_mhz(tokens[2]);
            }
            "MCLK:" => {
                table.mclk_max_mhz = parse_mhz(tokens[2]);
            }
            "VDDGFX_OFFSET:" | "VO:" => {
                table.vo_min_mv = parse_mv(tokens[1]);
                table.vo_max_mv = parse_mv(tokens[2]);
            }
            _ => {}
        }
    }
    table
}

/// Builds AMD `pp_od_clk_voltage` write commands (`s`, `m`, `vo`, followed by `c` commit).
pub fn build_amd_od_commands(profile: &GpuTuningProfile) -> Vec<String> {
    let mut cmds = Vec::new();
    if let (Some(min_c), Some(max_c)) = (profile.locked_core_min_mhz, profile.locked_core_max_mhz) {
        cmds.push(format!("s 0 {min_c}"));
        cmds.push(format!("s 1 {max_c}"));
    } else if let Some(offset) = profile.core_clock_offset_mhz {
        if offset != 0 {
            cmds.push(format!("s 1 {offset:+}"));
        }
    }
    if let Some(mem_offset) = profile.mem_clock_offset_mhz {
        if mem_offset != 0 {
            cmds.push(format!("m 1 {mem_offset:+}"));
        }
    }
    if let Some(vo) = profile.voltage_offset_mv {
        cmds.push(format!("vo {vo}"));
    }
    if let Some(vf) = &profile.vf_curve {
        if vf.enabled {
            for (idx, pt) in vf.points.iter().enumerate() {
                cmds.push(format!("vc {idx} {} {}", pt.clock_mhz, pt.voltage_mv));
            }
        }
    }
    if !cmds.is_empty() {
        cmds.push("c".to_string());
    }
    cmds
}

/// Computes a deterministic checksum over a short numeric compute kernel
/// used by the guarded auto-tuner to detect silent arithmetic corruption.
pub fn compute_stability_checksum(seed: u64, iterations: usize) -> u64 {
    let mut acc = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    for i in 0..iterations {
        let x = (i as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        acc = acc.rotate_left(13) ^ x;
        acc = acc
            .wrapping_mul(0x94D0_49BB_1331_11EB)
            .wrapping_add(i as u64);
    }
    std::hint::black_box(acc)
}

#[derive(Debug, Clone, Copy)]
pub struct StabilityReading {
    pub temp_c: f64,
    pub clock_mhz: u32,
    pub checksum_ok: bool,
    pub driver_ok: bool,
}

/// Runs a stepped, safety-bounded Auto-UV / Auto-OC sequence using caller-supplied
/// hardware apply/sample hooks. Immediately reverts to the last known stable profile
/// on thermal breach, >15% clock drop, checksum mismatch, or driver error.
pub fn run_stepped_autotune<ApplyFn, SampleFn>(
    base: &GpuTuningProfile,
    limits: &GpuTuningLimits,
    config: &AutoTuneConfig,
    mut apply: ApplyFn,
    mut sample: SampleFn,
) -> AutoTuneReport
where
    ApplyFn: FnMut(&GpuTuningProfile) -> Result<(), String>,
    SampleFn: FnMut() -> StabilityReading,
{
    let mut last_stable = base.clone();
    let baseline = sample();
    let baseline_clock = baseline.clock_mhz;
    let mut steps_tested = 0u32;

    for step in 1..=config.max_steps {
        let mut candidate = last_stable.clone();
        match config.mode {
            AutoTuneMode::Undervolt => {
                let next_vo = candidate.voltage_offset_mv.unwrap_or(0) + config.step_mv;
                candidate.voltage_offset_mv = Some(next_vo);
            }
            AutoTuneMode::Overclock => {
                let next_core = candidate.core_clock_offset_mhz.unwrap_or(0) + config.step_mhz;
                candidate.core_clock_offset_mhz = Some(next_core);
            }
        }

        if let Err(err) = validate_profile(&candidate, limits) {
            return AutoTuneReport {
                mode: config.mode,
                steps_tested,
                reverted: false,
                reason: format!("Reached hardware limit at step {step}: {err}"),
                confirmed_profile: last_stable,
            };
        }

        if let Err(err) = apply(&candidate) {
            let _ = apply(&last_stable);
            return AutoTuneReport {
                mode: config.mode,
                steps_tested,
                reverted: true,
                reason: format!(
                    "Driver rejected step {step} ({err}); reverted to last stable profile"
                ),
                confirmed_profile: last_stable,
            };
        }

        steps_tested = step;
        let reading = sample();
        let thermal_breach = reading.temp_c > config.max_temp_c;
        let clock_drop =
            baseline_clock > 0 && (reading.clock_mhz as f64) < (baseline_clock as f64 * 0.85);
        if !reading.driver_ok || !reading.checksum_ok || thermal_breach || clock_drop {
            let _ = apply(&last_stable);
            let cause = if !reading.driver_ok {
                "driver reset/error"
            } else if !reading.checksum_ok {
                "compute checksum mismatch"
            } else if thermal_breach {
                "thermal threshold breached"
            } else {
                "clock stability drop"
            };
            return AutoTuneReport {
                mode: config.mode,
                steps_tested,
                reverted: true,
                reason: format!("Auto-tune stopped at step {step} ({cause}); reverted safely"),
                confirmed_profile: last_stable,
            };
        }

        last_stable = candidate;
    }

    AutoTuneReport {
        mode: config.mode,
        steps_tested,
        reverted: false,
        reason: format!("Confirmed stable after {steps_tested} steps"),
        confirmed_profile: last_stable,
    }
}

pub fn default_profiles_path() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .map(|root| root.join("voltix").join("gpu_profiles.json"))
}

pub fn load_profiles(path: &Path) -> BTreeMap<String, GpuTuningProfile> {
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

pub fn save_profiles(
    path: &Path,
    profiles: &BTreeMap<String, GpuTuningProfile>,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let json = serde_json::to_string_pretty(profiles)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    fs::write(&tmp, json)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "method", content = "params")]
pub enum RpcRequest {
    Ping,
    QueryLimits {
        gpu_id: String,
    },
    ApplyProfile {
        profile: GpuTuningProfile,
    },
    ApplyFanCurve {
        gpu_id: String,
        fan_curve: FanCurveConfig,
    },
    ResetFan {
        gpu_id: String,
    },
    ResetGpu {
        gpu_id: String,
    },
    StartAutoTune {
        gpu_id: String,
        config: AutoTuneConfig,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", content = "data")]
pub enum RpcResponse {
    Pong { version: String },
    Limits(GpuTuningLimits),
    Applied { message: String },
    AutoTuneResult(AutoTuneReport),
    Error { message: String },
}

#[cfg(unix)]
pub mod client {
    use super::*;
    use std::io::{BufRead, BufReader, ErrorKind, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum RpcClientError {
        PermissionDenied(String),
        Unavailable(String),
        Protocol(String),
    }

    impl std::fmt::Display for RpcClientError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::PermissionDenied(s) | Self::Unavailable(s) | Self::Protocol(s) => {
                    write!(f, "{s}")
                }
            }
        }
    }

    pub fn send_request_typed(
        socket_path: &Path,
        req: &RpcRequest,
    ) -> Result<RpcResponse, RpcClientError> {
        let mut stream = UnixStream::connect(socket_path).map_err(|e| match e.kind() {
            ErrorKind::PermissionDenied => RpcClientError::PermissionDenied(format!(
                "Permission denied accessing {} ({e})",
                socket_path.display()
            )),
            _ => RpcClientError::Unavailable(format!(
                "voltixd unavailable at {} ({e})",
                socket_path.display()
            )),
        })?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let mut payload =
            serde_json::to_string(req).map_err(|e| RpcClientError::Protocol(e.to_string()))?;
        payload.push('\n');
        stream
            .write_all(payload.as_bytes())
            .map_err(|e| RpcClientError::Protocol(format!("IPC write failed: {e}")))?;
        stream
            .flush()
            .map_err(|e| RpcClientError::Protocol(format!("IPC flush failed: {e}")))?;

        let mut line = String::new();
        let mut reader = BufReader::new(stream);
        reader
            .read_line(&mut line)
            .map_err(|e| RpcClientError::Protocol(format!("IPC read failed: {e}")))?;
        serde_json::from_str(line.trim())
            .map_err(|e| RpcClientError::Protocol(format!("Malformed IPC response: {e}")))
    }

    pub fn send_request(socket_path: &Path, req: &RpcRequest) -> Result<RpcResponse, String> {
        send_request_typed(socket_path, req).map_err(|e| e.to_string())
    }

    pub fn is_daemon_reachable(socket_path: &Path) -> bool {
        matches!(
            send_request_typed(socket_path, &RpcRequest::Ping),
            Ok(RpcResponse::Pong { .. })
        )
    }

    /// Launches the privilege-separated `voltixd` helper via `pkexec` without elevating the GUI.
    /// Inside a Flatpak sandbox, delegates to `flatpak-spawn --host pkexec voltixd`.
    pub fn launch_daemon_via_pkexec(socket_path: &Path) -> Result<std::process::Child, String> {
        if crate::platform::is_flatpak() {
            return std::process::Command::new("flatpak-spawn")
                .arg("--host")
                .arg("pkexec")
                .arg("voltixd")
                .arg("--socket")
                .arg(socket_path)
                .spawn()
                .map_err(|e| e.to_string());
        }
        let daemon_bin = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("voltixd")))
            .filter(|p| p.exists())
            .unwrap_or_else(|| PathBuf::from("voltixd"));
        std::process::Command::new("pkexec")
            .arg(daemon_bin)
            .arg("--socket")
            .arg(socket_path)
            .spawn()
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_profile_strictly_against_hardware_bounds() {
        let limits = GpuTuningLimits::conservative_default("drm:card0", GpuVendor::Amd);
        let mut profile = GpuTuningProfile {
            gpu_id: "drm:card0".into(),
            power_limit_w: Some(220.0),
            core_clock_offset_mhz: Some(60),
            mem_clock_offset_mhz: Some(100),
            voltage_offset_mv: Some(-40),
            fan_curve: Some(FanCurveConfig {
                enabled: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(validate_profile(&profile, &limits).is_ok());

        profile.power_limit_w = Some(500.0);
        assert_eq!(
            validate_profile(&profile, &limits),
            Err(TuningValidationError::PowerLimitOutOfBounds)
        );
        profile.power_limit_w = Some(220.0);
        profile.voltage_offset_mv = Some(-250);
        assert_eq!(
            validate_profile(&profile, &limits),
            Err(TuningValidationError::VoltageOffsetOutOfBounds)
        );
    }

    #[test]
    fn evaluates_fan_curve_linearly_and_respects_hysteresis() {
        let curve = FanCurveConfig {
            enabled: true,
            hysteresis_c: 4,
            points: vec![
                FanCurvePoint {
                    temp_c: 40,
                    pwm_percent: 20,
                },
                FanCurvePoint {
                    temp_c: 60,
                    pwm_percent: 60,
                },
                FanCurvePoint {
                    temp_c: 80,
                    pwm_percent: 100,
                },
            ],
        };
        assert_eq!(evaluate_fan_curve(&curve, 30.0, None, None), 20);
        assert_eq!(evaluate_fan_curve(&curve, 50.0, None, None), 40);
        assert_eq!(evaluate_fan_curve(&curve, 90.0, None, None), 100);
        // Cooling by 2 C (< 4 C hysteresis) holds previous PWM.
        assert_eq!(evaluate_fan_curve(&curve, 58.0, Some(60.0), Some(60)), 60);
        // Cooling by 5 C (>= 4 C hysteresis) drops PWM.
        assert_eq!(evaluate_fan_curve(&curve, 55.0, Some(60.0), Some(60)), 50);
    }

    #[test]
    fn parses_amd_overdrive_table_and_builds_commit_commands() {
        let sample = "\
OD_SCLK:
0: 500Mhz
1: 2500Mhz
OD_RANGE:
SCLK:     500Mhz       3000Mhz
MCLK:     97Mhz        1250Mhz
VDDGFX_OFFSET:  -120mV    50mV
";
        let table = parse_amd_od_clk_voltage(sample);
        assert_eq!(table.sclk_min_mhz, Some(500));
        assert_eq!(table.sclk_max_mhz, Some(3000));
        assert_eq!(table.mclk_max_mhz, Some(1250));
        assert_eq!(table.vo_min_mv, Some(-120));
        assert_eq!(table.vo_max_mv, Some(50));

        let cmds = build_amd_od_commands(&GpuTuningProfile {
            gpu_id: "drm:card0".into(),
            voltage_offset_mv: Some(-30),
            locked_core_min_mhz: Some(800),
            locked_core_max_mhz: Some(2400),
            ..Default::default()
        });
        assert_eq!(cmds, vec!["s 0 800", "s 1 2400", "vo -30", "c"]);
    }

    #[test]
    fn validates_vf_curve_and_emits_amd_vc_commands() {
        let limits = GpuTuningLimits::conservative_default("drm:card0", GpuVendor::Amd);
        let profile = GpuTuningProfile {
            gpu_id: "drm:card0".into(),
            vf_curve: Some(VfCurveConfig {
                enabled: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(validate_profile(&profile, &limits).is_ok());
        let cmds = build_amd_od_commands(&profile);
        assert_eq!(
            cmds,
            vec!["vc 0 1600 850", "vc 1 2100 950", "vc 2 2550 1050", "c"]
        );
    }

    #[test]
    fn nvidia_validation_allows_zero_or_none_voltage_offset_and_rejects_nonzero() {
        let limits = GpuTuningLimits::conservative_default("nvml:0", GpuVendor::Nvidia);
        let mut p = GpuTuningProfile {
            gpu_id: "nvml:0".into(),
            power_limit_w: Some(115.0),
            core_clock_offset_mhz: Some(150),
            mem_clock_offset_mhz: Some(500),
            locked_core_min_mhz: Some(210),
            locked_core_max_mhz: Some(2550),
            voltage_offset_mv: None,
            ..Default::default()
        };
        assert!(validate_profile(&p, &limits).is_ok());
        p.voltage_offset_mv = Some(0);
        assert!(validate_profile(&p, &limits).is_ok());
        p.voltage_offset_mv = Some(-25);
        assert_eq!(
            validate_profile(&p, &limits),
            Err(TuningValidationError::VoltageOffsetOutOfBounds)
        );
    }

    #[test]
    fn fan_curve_rpc_requests_roundtrip() {
        let req = RpcRequest::ApplyFanCurve {
            gpu_id: "nvml:0".into(),
            fan_curve: FanCurveConfig {
                enabled: true,
                ..Default::default()
            },
        };
        let encoded = serde_json::to_string(&req).unwrap();
        let decoded: RpcRequest = serde_json::from_str(&encoded).unwrap();
        assert!(matches!(decoded, RpcRequest::ApplyFanCurve { .. }));
    }

    #[test]
    fn autotuner_reverts_immediately_on_thermal_or_checksum_failure() {
        let limits = GpuTuningLimits::conservative_default("drm:card0", GpuVendor::Amd);
        let base = GpuTuningProfile {
            gpu_id: "drm:card0".into(),
            voltage_offset_mv: Some(0),
            ..Default::default()
        };
        let mut applied_history = Vec::new();
        let mut step_idx = 0u32;
        let report = run_stepped_autotune(
            &base,
            &limits,
            &AutoTuneConfig::safe_undervolt(),
            |p| {
                applied_history.push(p.voltage_offset_mv);
                Ok(())
            },
            || {
                step_idx += 1;
                StabilityReading {
                    temp_c: 68.0,
                    clock_mhz: 2200,
                    checksum_ok: step_idx < 4, // baseline + 2 good steps, fail on step 3
                    driver_ok: true,
                }
            },
        );
        assert!(report.reverted);
        assert_eq!(report.confirmed_profile.voltage_offset_mv, Some(-20));
        assert_eq!(applied_history.last().copied().flatten(), Some(-20));
    }

    #[test]
    fn profiles_roundtrip_to_json_file() {
        let path = std::env::temp_dir().join("voltix_test_gpu_profiles.json");
        let _ = fs::remove_file(&path);
        let mut map = BTreeMap::new();
        map.insert(
            "drm:card0".into(),
            GpuTuningProfile {
                gpu_id: "drm:card0".into(),
                power_limit_w: Some(230.0),
                voltage_offset_mv: Some(-25),
                ..Default::default()
            },
        );
        save_profiles(&path, &map).unwrap();
        assert_eq!(load_profiles(&path), map);
        let _ = fs::remove_file(&path);
    }
}
