//! `voltixd` — Minimal, auditable privilege-separated GPU tuning helper.
//!
//! Communicates with the unprivileged Voltix GUI over a local Unix domain socket
//! (`/run/voltixd.sock` by default) using newline-delimited JSON-RPC.
//! Always validates hardware limits before writing to sysfs or NVML, and restores
//! automatic hardware fan control when exiting.

#[cfg(target_os = "linux")]
mod daemon {
    use std::collections::HashMap;
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    };
    use std::thread;
    use std::time::Duration;

    use voltix::gpu_tuning::{
        build_amd_od_commands, compute_stability_checksum, evaluate_fan_curve,
        parse_amd_od_clk_voltage, run_stepped_autotune, validate_profile, AutoTuneConfig,
        FanCurveConfig, GpuTuningLimits, GpuTuningProfile, RpcRequest, RpcResponse,
        StabilityReading,
    };
    use voltix::models::telemetry::GpuVendor;

    struct FanCurveState {
        hwmon_dir: PathBuf,
        curve: FanCurveConfig,
        last_temp_c: Option<f64>,
        last_pwm: Option<u32>,
    }

    struct FanControllerGuard {
        active: Arc<Mutex<HashMap<String, FanCurveState>>>,
        shutdown: Arc<AtomicBool>,
    }

    impl Drop for FanControllerGuard {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::SeqCst);
            if let Ok(map) = self.active.lock() {
                for state in map.values() {
                    // Restore automatic hardware fan control on daemon exit.
                    let _ = fs::write(state.hwmon_dir.join("pwm1_enable"), "2\n");
                }
            }
        }
    }

    pub fn run(socket_path: &Path) -> Result<(), String> {
        if socket_path.exists() {
            let _ = fs::remove_file(socket_path);
        }
        if let Some(parent) = socket_path.parent() {
            let _ = fs::create_dir_all(parent);
        }

        let listener = UnixListener::bind(socket_path)
            .map_err(|e| format!("Failed to bind {}: {e}", socket_path.display()))?;
        let _ = fs::set_permissions(socket_path, fs::Permissions::from_mode(0o660));

        let active_fans: Arc<Mutex<HashMap<String, FanCurveState>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let _guard = FanControllerGuard {
            active: active_fans.clone(),
            shutdown: shutdown.clone(),
        };

        // Background fan-curve evaluator loop (1 Hz with hysteresis).
        {
            let fans = active_fans.clone();
            let stop = shutdown.clone();
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if let Ok(mut map) = fans.lock() {
                        for state in map.values_mut() {
                            if !state.curve.enabled {
                                continue;
                            }
                            if let Some(temp_c) = read_temp_c(&state.hwmon_dir.join("temp1_input")) {
                                let target_pct = evaluate_fan_curve(
                                    &state.curve,
                                    temp_c,
                                    state.last_temp_c,
                                    state.last_pwm,
                                );
                                let pwm_raw = ((target_pct as f64 / 100.0) * 255.0)
                                    .round()
                                    .clamp(0.0, 255.0) as u32;
                                let _ = fs::write(state.hwmon_dir.join("pwm1_enable"), "1\n");
                                let _ = fs::write(
                                    state.hwmon_dir.join("pwm1"),
                                    format!("{pwm_raw}\n"),
                                );
                                state.last_temp_c = Some(temp_c);
                                state.last_pwm = Some(target_pct);
                            }
                        }
                    }
                    thread::sleep(Duration::from_secs(1));
                }
            });
        }

        eprintln!("voltixd listening on {}", socket_path.display());
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    let fans = active_fans.clone();
                    thread::spawn(move || handle_client(stream, fans));
                }
                Err(err) => {
                    eprintln!("voltixd accept error: {err}");
                }
            }
        }
        Ok(())
    }

    fn handle_client(mut stream: UnixStream, fans: Arc<Mutex<HashMap<String, FanCurveState>>>) {
        let mut line = String::new();
        let Ok(cloned) = stream.try_clone() else {
            return;
        };
        let mut reader = BufReader::new(cloned);
        if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
            return;
        }
        let response = match serde_json::from_str::<RpcRequest>(line.trim()) {
            Ok(req) => dispatch(req, &fans),
            Err(err) => RpcResponse::Error {
                message: format!("Invalid JSON-RPC request: {err}"),
            },
        };
        if let Ok(mut out) = serde_json::to_string(&response) {
            out.push('\n');
            let _ = stream.write_all(out.as_bytes());
            let _ = stream.flush();
        }
    }

    fn dispatch(
        req: RpcRequest,
        fans: &Arc<Mutex<HashMap<String, FanCurveState>>>,
    ) -> RpcResponse {
        match req {
            RpcRequest::Ping => RpcResponse::Pong {
                version: env!("CARGO_PKG_VERSION").to_string(),
            },
            RpcRequest::QueryLimits { gpu_id } => match query_hardware_limits(&gpu_id) {
                Ok(limits) => RpcResponse::Limits(limits),
                Err(message) => RpcResponse::Error { message },
            },
            RpcRequest::ApplyProfile { profile } => match apply_profile_hw(&profile, fans) {
                Ok(message) => RpcResponse::Applied { message },
                Err(message) => RpcResponse::Error { message },
            },
            RpcRequest::ResetGpu { gpu_id } => match reset_gpu_hw(&gpu_id, fans) {
                Ok(message) => RpcResponse::Applied { message },
                Err(message) => RpcResponse::Error { message },
            },
            RpcRequest::StartAutoTune { gpu_id, config } => {
                run_autotune_hw(&gpu_id, &config, fans)
            }
        }
    }

    fn resolve_drm_paths(gpu_id: &str) -> Option<(PathBuf, Option<PathBuf>)> {
        let card = gpu_id.strip_prefix("drm:")?;
        if !card.starts_with("card") || !card[4..].chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let device_dir = PathBuf::from("/sys/class/drm").join(card).join("device");
        if !device_dir.exists() {
            return None;
        }
        let hwmon_dir = fs::read_dir(device_dir.join("hwmon"))
            .ok()
            .and_then(|rd| rd.flatten().map(|e| e.path()).find(|p| p.is_dir()));
        Some((device_dir, hwmon_dir))
    }

    fn query_hardware_limits(gpu_id: &str) -> Result<GpuTuningLimits, String> {
        if let Some((device_dir, hwmon_dir)) = resolve_drm_paths(gpu_id) {
            let mut limits = GpuTuningLimits::conservative_default(gpu_id, GpuVendor::Amd);
            if let Some(hw) = hwmon_dir {
                if let (Some(min_uw), Some(max_uw)) = (
                    read_u64(&hw.join("power1_cap_min")),
                    read_u64(&hw.join("power1_cap_max")),
                ) {
                    limits.supports_power_limit = true;
                    limits.power_min_w = min_uw as f64 / 1_000_000.0;
                    limits.power_max_w = max_uw as f64 / 1_000_000.0;
                    limits.power_default_w = read_u64(&hw.join("power1_cap_default"))
                        .map(|v| v as f64 / 1_000_000.0)
                        .unwrap_or((limits.power_min_w + limits.power_max_w) * 0.5);
                }
                limits.supports_fan_curve = hw.join("pwm1").exists();
            }
            if let Ok(od) = fs::read_to_string(device_dir.join("pp_od_clk_voltage")) {
                let table = parse_amd_od_clk_voltage(&od);
                if let (Some(min_mv), Some(max_mv)) = (table.vo_min_mv, table.vo_max_mv) {
                    limits.supports_voltage_offset = true;
                    limits.voltage_offset_min_mv = min_mv;
                    limits.voltage_offset_max_mv = max_mv;
                }
            }
            return Ok(limits);
        }

        if let Some(idx_str) = gpu_id.strip_prefix("nvml:") {
            let index: u32 = idx_str
                .parse()
                .map_err(|_| format!("Invalid NVML GPU index: {gpu_id}"))?;
            let nvml = nvml_wrapper::Nvml::init().map_err(|e| format!("NVML init failed: {e}"))?;
            let device = nvml
                .device_by_index(index)
                .map_err(|e| format!("NVML device {index} not found: {e}"))?;
            let mut limits = GpuTuningLimits::conservative_default(gpu_id, GpuVendor::Nvidia);
            if let Ok(constraints) = device.power_management_limit_constraints() {
                limits.supports_power_limit = true;
                limits.power_min_w = constraints.min_limit as f64 / 1000.0;
                limits.power_max_w = constraints.max_limit as f64 / 1000.0;
                limits.power_default_w = device
                    .power_management_limit_default()
                    .map(|mw| mw as f64 / 1000.0)
                    .unwrap_or(limits.power_max_w);
            }
            return Ok(limits);
        }

        Err(format!("Unsupported GPU target: {gpu_id}"))
    }

    fn apply_profile_hw(
        profile: &GpuTuningProfile,
        fans: &Arc<Mutex<HashMap<String, FanCurveState>>>,
    ) -> Result<String, String> {
        let limits = query_hardware_limits(&profile.gpu_id)?;
        validate_profile(profile, &limits).map_err(|e| e.to_string())?;

        if let Some((device_dir, hwmon_dir)) = resolve_drm_paths(&profile.gpu_id) {
            if let (Some(power_w), Some(hw)) = (profile.power_limit_w, hwmon_dir.as_ref()) {
                let microwatts = (power_w * 1_000_000.0).round() as u64;
                fs::write(hw.join("power1_cap"), format!("{microwatts}\n"))
                    .map_err(|e| format!("Failed writing power1_cap: {e}"))?;
            }
            let od_cmds = build_amd_od_commands(profile);
            if !od_cmds.is_empty() {
                let od_path = device_dir.join("pp_od_clk_voltage");
                for cmd in od_cmds {
                    fs::write(&od_path, format!("{cmd}\n"))
                        .map_err(|e| format!("Failed writing pp_od_clk_voltage ({cmd}): {e}"))?;
                }
            }
            if let (Some(curve), Some(hw)) = (&profile.fan_curve, hwmon_dir) {
                if let Ok(mut map) = fans.lock() {
                    if curve.enabled {
                        map.insert(
                            profile.gpu_id.clone(),
                            FanCurveState {
                                hwmon_dir: hw,
                                curve: curve.clone(),
                                last_temp_c: None,
                                last_pwm: None,
                            },
                        );
                    } else {
                        map.remove(&profile.gpu_id);
                        let _ = fs::write(hw.join("pwm1_enable"), "2\n");
                    }
                }
            }
            return Ok(format!("Applied AMD profile for {}", profile.gpu_id));
        }

        if let Some(idx_str) = profile.gpu_id.strip_prefix("nvml:") {
            let index: u32 = idx_str
                .parse()
                .map_err(|_| format!("Invalid NVML index: {}", profile.gpu_id))?;
            let nvml = nvml_wrapper::Nvml::init().map_err(|e| format!("NVML init failed: {e}"))?;
            let mut device = nvml
                .device_by_index(index)
                .map_err(|e| format!("NVML device {index} not found: {e}"))?;
            if let Some(power_w) = profile.power_limit_w {
                let mw = (power_w * 1000.0).round() as u32;
                device
                    .set_power_management_limit(mw)
                    .map_err(|e| format!("NVML set_power_management_limit failed: {e}"))?;
            }
            if let (Some(min_c), Some(max_c)) =
                (profile.locked_core_min_mhz, profile.locked_core_max_mhz)
            {
                device
                    .set_gpu_locked_clocks(
                        nvml_wrapper::enums::device::GpuLockedClocksSetting::Numeric {
                            min_clock_mhz: min_c,
                            max_clock_mhz: max_c,
                        },
                    )
                    .map_err(|e| format!("NVML set_gpu_locked_clocks failed: {e}"))?;
            }
            return Ok(format!("Applied NVIDIA profile for {}", profile.gpu_id));
        }

        Err(format!("Unsupported GPU target: {}", profile.gpu_id))
    }

    fn reset_gpu_hw(
        gpu_id: &str,
        fans: &Arc<Mutex<HashMap<String, FanCurveState>>>,
    ) -> Result<String, String> {
        if let Some((device_dir, hwmon_dir)) = resolve_drm_paths(gpu_id) {
            if let Ok(mut map) = fans.lock() {
                map.remove(gpu_id);
            }
            if let Some(hw) = hwmon_dir {
                let _ = fs::write(hw.join("pwm1_enable"), "2\n");
                if let Some(def_uw) = read_u64(&hw.join("power1_cap_default")) {
                    let _ = fs::write(hw.join("power1_cap"), format!("{def_uw}\n"));
                }
            }
            let od_path = device_dir.join("pp_od_clk_voltage");
            if od_path.exists() {
                let _ = fs::write(&od_path, "r\n");
                let _ = fs::write(&od_path, "c\n");
            }
            return Ok(format!("Reset AMD GPU {gpu_id} to stock defaults"));
        }

        if let Some(idx_str) = gpu_id.strip_prefix("nvml:") {
            let index: u32 = idx_str
                .parse()
                .map_err(|_| format!("Invalid NVML index: {gpu_id}"))?;
            let nvml = nvml_wrapper::Nvml::init().map_err(|e| format!("NVML init failed: {e}"))?;
            let mut device = nvml
                .device_by_index(index)
                .map_err(|e| format!("NVML device {index} not found: {e}"))?;
            if let Ok(def_mw) = device.power_management_limit_default() {
                let _ = device.set_power_management_limit(def_mw);
            }
            let _ = device.reset_gpu_locked_clocks();
            return Ok(format!("Reset NVIDIA GPU {gpu_id} to stock defaults"));
        }

        Err(format!("Unsupported GPU target: {gpu_id}"))
    }

    fn run_autotune_hw(
        gpu_id: &str,
        config: &AutoTuneConfig,
        fans: &Arc<Mutex<HashMap<String, FanCurveState>>>,
    ) -> RpcResponse {
        let limits = match query_hardware_limits(gpu_id) {
            Ok(l) => l,
            Err(message) => return RpcResponse::Error { message },
        };
        let base = GpuTuningProfile {
            gpu_id: gpu_id.to_string(),
            ..Default::default()
        };
        let expected_checksum = compute_stability_checksum(0x564F_4C54_4958, 250_000);
        let report = run_stepped_autotune(
            &base,
            &limits,
            config,
            |profile| apply_profile_hw(profile, fans).map(|_| ()),
            || {
                let actual = compute_stability_checksum(0x564F_4C54_4958, 250_000);
                let (temp_c, clock_mhz, driver_ok) = sample_gpu_health(gpu_id);
                StabilityReading {
                    temp_c,
                    clock_mhz,
                    checksum_ok: actual == expected_checksum,
                    driver_ok,
                }
            },
        );
        RpcResponse::AutoTuneResult(report)
    }

    fn sample_gpu_health(gpu_id: &str) -> (f64, u32, bool) {
        if let Some((device_dir, hwmon_dir)) = resolve_drm_paths(gpu_id) {
            let temp = hwmon_dir
                .as_ref()
                .and_then(|hw| read_temp_c(&hw.join("temp1_input")))
                .unwrap_or(0.0);
            let clk = fs::read_to_string(device_dir.join("pp_dpm_sclk"))
                .ok()
                .and_then(|s| voltix::platform::linux::drm::parse_active_dpm_mhz(&s))
                .unwrap_or(0);
            return (temp, clk, true);
        }
        if let Some(idx_str) = gpu_id.strip_prefix("nvml:") {
            if let (Ok(index), Ok(nvml)) = (idx_str.parse::<u32>(), nvml_wrapper::Nvml::init()) {
                if let Ok(device) = nvml.device_by_index(index) {
                    let temp = device
                        .temperature(nvml_wrapper::enum_wrappers::device::TemperatureSensor::Gpu)
                        .map(|t| t as f64)
                        .unwrap_or(0.0);
                    let clk = device
                        .clock_info(nvml_wrapper::enum_wrappers::device::Clock::Graphics)
                        .unwrap_or(0);
                    return (temp, clk, true);
                }
            }
            return (0.0, 0, false);
        }
        (0.0, 0, false)
    }

    fn read_u64(path: &Path) -> Option<u64> {
        fs::read_to_string(path).ok()?.trim().parse().ok()
    }

    fn read_temp_c(path: &Path) -> Option<f64> {
        read_u64(path).map(|m| m as f64 / 1000.0)
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    {
        let mut args = std::env::args().skip(1);
        let mut socket_path = std::path::PathBuf::from(voltix::gpu_tuning::DEFAULT_SOCKET_PATH);
        while let Some(arg) = args.next() {
            if arg == "--socket" {
                if let Some(p) = args.next() {
                    socket_path = std::path::PathBuf::from(p);
                }
            }
        }
        if let Err(err) = daemon::run(&socket_path) {
            eprintln!("voltixd error: {err}");
            std::process::exit(1);
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("voltixd is only supported on Linux");
        std::process::exit(1);
    }
}
