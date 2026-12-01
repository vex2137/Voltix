//! `voltixd` — Minimal, auditable privilege-separated GPU tuning helper.
//!
//! Communicates with the unprivileged Voltix GUI over a local Unix domain socket
//! (`/run/voltixd.sock` by default) using newline-delimited JSON-RPC.
//! Always validates hardware limits before writing to sysfs or NVML, and restores
//! automatic hardware fan control when exiting.

#[cfg(target_os = "linux")]
mod daemon {
    use std::collections::HashMap;
    use std::ffi::CString;
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::os::fd::AsRawFd;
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

    enum FanTarget {
        Hwmon(PathBuf),
        Nvml { index: u32, num_fans: u32 },
    }

    struct FanCurveState {
        target: FanTarget,
        curve: FanCurveConfig,
        last_temp_c: Option<f64>,
        last_pwm: Option<u32>,
    }

    /// Dynamic NVML tuning symbols not wrapped in `nvml-wrapper 0.10`
    /// (`nvmlDeviceSetGpcClkVfOffset`, `nvmlDeviceSetMemClkVfOffset`,
    /// `nvmlDeviceSetFanSpeed_v2`, `nvmlDeviceSetDefaultFanSpeed_v2`).
    struct NvmlExt {
        lib: *mut libc::c_void,
        set_gpc_clk_vf_offset:
            Option<unsafe extern "C" fn(*mut libc::c_void, libc::c_int) -> libc::c_uint>,
        set_mem_clk_vf_offset:
            Option<unsafe extern "C" fn(*mut libc::c_void, libc::c_int) -> libc::c_uint>,
        set_fan_speed_v2: Option<
            unsafe extern "C" fn(*mut libc::c_void, libc::c_uint, libc::c_uint) -> libc::c_uint,
        >,
        set_default_fan_speed_v2:
            Option<unsafe extern "C" fn(*mut libc::c_void, libc::c_uint) -> libc::c_uint>,
    }

    impl NvmlExt {
        fn load() -> Option<Self> {
            let names = [c"libnvidia-ml.so.1", c"libnvidia-ml.so"];
            let mut lib = std::ptr::null_mut();
            for name in names {
                lib = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_NOLOAD) };
                if lib.is_null() {
                    lib = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_LAZY) };
                }
                if !lib.is_null() {
                    break;
                }
            }
            if lib.is_null() {
                return None;
            }
            unsafe {
                let sym = |n: &std::ffi::CStr| libc::dlsym(lib, n.as_ptr());
                let gpc = sym(c"nvmlDeviceSetGpcClkVfOffset");
                let mem = sym(c"nvmlDeviceSetMemClkVfOffset");
                let fan = sym(c"nvmlDeviceSetFanSpeed_v2");
                let fan_def = sym(c"nvmlDeviceSetDefaultFanSpeed_v2");
                Some(Self {
                    lib,
                    set_gpc_clk_vf_offset: (!gpc.is_null()).then(|| std::mem::transmute(gpc)),
                    set_mem_clk_vf_offset: (!mem.is_null()).then(|| std::mem::transmute(mem)),
                    set_fan_speed_v2: (!fan.is_null()).then(|| std::mem::transmute(fan)),
                    set_default_fan_speed_v2: (!fan_def.is_null())
                        .then(|| std::mem::transmute(fan_def)),
                })
            }
        }

        fn set_core_offset(&self, dev: &nvml_wrapper::Device<'_>, mhz: i32) -> Result<(), String> {
            let f = self
                .set_gpc_clk_vf_offset
                .ok_or_else(|| "nvmlDeviceSetGpcClkVfOffset unavailable in driver".to_string())?;
            let rc = unsafe { f(dev.handle().cast(), mhz) };
            map_nvml_rc("Core offset", rc)
        }

        fn set_mem_offset(&self, dev: &nvml_wrapper::Device<'_>, mhz: i32) -> Result<(), String> {
            let f = self
                .set_mem_clk_vf_offset
                .ok_or_else(|| "nvmlDeviceSetMemClkVfOffset unavailable in driver".to_string())?;
            let rc = unsafe { f(dev.handle().cast(), mhz) };
            map_nvml_rc("Memory offset", rc)
        }

        fn set_fan_pct(
            &self,
            dev: &nvml_wrapper::Device<'_>,
            fan_idx: u32,
            pct: u32,
        ) -> Result<(), String> {
            let f = self
                .set_fan_speed_v2
                .ok_or_else(|| "nvmlDeviceSetFanSpeed_v2 unavailable in driver".to_string())?;
            let rc = unsafe { f(dev.handle().cast(), fan_idx, pct.min(100)) };
            map_nvml_rc("Fan speed", rc)
        }

        fn reset_fan_auto(
            &self,
            dev: &nvml_wrapper::Device<'_>,
            fan_idx: u32,
        ) -> Result<(), String> {
            let f = self.set_default_fan_speed_v2.ok_or_else(|| {
                "nvmlDeviceSetDefaultFanSpeed_v2 unavailable in driver".to_string()
            })?;
            let rc = unsafe { f(dev.handle().cast(), fan_idx) };
            map_nvml_rc("Auto fan restore", rc)
        }
    }

    impl Drop for NvmlExt {
        fn drop(&mut self) {
            if !self.lib.is_null() {
                unsafe { libc::dlclose(self.lib) };
            }
        }
    }

    fn map_nvml_rc(op: &str, rc: libc::c_uint) -> Result<(), String> {
        match rc {
            0 => Ok(()),
            2 => Err(format!(
                "{op}: invalid argument (NVML_ERROR_INVALID_ARGUMENT)"
            )),
            3 => Err(format!(
                "{op}: unsupported by this GPU/driver (NVML_ERROR_NOT_SUPPORTED)"
            )),
            4 => Err(format!(
                "{op}: permission denied (NVML_ERROR_NO_PERMISSION)"
            )),
            code => Err(format!("{op}: NVML error code {code}")),
        }
    }

    fn restore_fan_target_auto(target: &FanTarget) {
        match target {
            FanTarget::Hwmon(hw) => {
                let _ = fs::write(hw.join("pwm1_enable"), "2\n");
            }
            FanTarget::Nvml { index, num_fans } => {
                if let (Ok(nvml), Some(ext)) = (nvml_wrapper::Nvml::init(), NvmlExt::load()) {
                    if let Ok(dev) = nvml.device_by_index(*index) {
                        for fan_idx in 0..(*num_fans).max(1) {
                            let _ = ext.reset_fan_auto(&dev, fan_idx);
                        }
                    }
                }
            }
        }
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
                    restore_fan_target_auto(&state.target);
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
        let pkexec_uid = std::env::var("PKEXEC_UID")
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok());
        configure_socket_permissions(socket_path, pkexec_uid);

        let active_fans: Arc<Mutex<HashMap<String, FanCurveState>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let _guard = FanControllerGuard {
            active: active_fans.clone(),
            shutdown: shutdown.clone(),
        };

        // Background fan-curve evaluator loop (1 Hz with hysteresis) for both AMD hwmon & NVIDIA NVML.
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
                            match &state.target {
                                FanTarget::Hwmon(hwmon_dir) => {
                                    if let Some(temp_c) =
                                        read_temp_c(&hwmon_dir.join("temp1_input"))
                                    {
                                        let target_pct = evaluate_fan_curve(
                                            &state.curve,
                                            temp_c,
                                            state.last_temp_c,
                                            state.last_pwm,
                                        );
                                        let pwm_raw = ((target_pct as f64 / 100.0) * 255.0)
                                            .round()
                                            .clamp(0.0, 255.0)
                                            as u32;
                                        let _ = fs::write(hwmon_dir.join("pwm1_enable"), "1\n");
                                        let _ = fs::write(
                                            hwmon_dir.join("pwm1"),
                                            format!("{pwm_raw}\n"),
                                        );
                                        state.last_temp_c = Some(temp_c);
                                        state.last_pwm = Some(target_pct);
                                    }
                                }
                                FanTarget::Nvml { index, num_fans } => {
                                    if let (Ok(nvml), Some(ext)) =
                                        (nvml_wrapper::Nvml::init(), NvmlExt::load())
                                    {
                                        if let Ok(dev) = nvml.device_by_index(*index) {
                                            if let Ok(temp_u32) = dev.temperature(
                                                nvml_wrapper::enum_wrappers::device::TemperatureSensor::Gpu,
                                            ) {
                                                let temp_c = temp_u32 as f64;
                                                let target_pct = evaluate_fan_curve(
                                                    &state.curve,
                                                    temp_c,
                                                    state.last_temp_c,
                                                    state.last_pwm,
                                                );
                                                for fan_idx in 0..(*num_fans).max(1) {
                                                    let _ = ext.set_fan_pct(&dev, fan_idx, target_pct);
                                                }
                                                state.last_temp_c = Some(temp_c);
                                                state.last_pwm = Some(target_pct);
                                            }
                                        }
                                    }
                                }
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
                    thread::spawn(move || handle_client(stream, fans, pkexec_uid));
                }
                Err(err) => {
                    eprintln!("voltixd accept error: {err}");
                }
            }
        }
        Ok(())
    }

    fn lookup_group_gid(name: &str) -> Option<u32> {
        let cname = CString::new(name).ok()?;
        let grp = unsafe { libc::getgrnam(cname.as_ptr()) };
        if grp.is_null() {
            None
        } else {
            Some(unsafe { (*grp).gr_gid })
        }
    }

    fn is_uid_in_group(uid: u32, target_gid: u32) -> bool {
        let pw = unsafe { libc::getpwuid(uid) };
        if pw.is_null() {
            return false;
        }
        let primary_gid = unsafe { (*pw).pw_gid };
        if primary_gid == target_gid {
            return true;
        }
        let user_name = unsafe { (*pw).pw_name };
        if user_name.is_null() {
            return false;
        }
        let mut ngroups: libc::c_int = 32;
        let mut groups = vec![0 as libc::gid_t; ngroups as usize];
        let rc = unsafe {
            libc::getgrouplist(user_name, primary_gid, groups.as_mut_ptr(), &mut ngroups)
        };
        if rc < 0 && ngroups > 0 {
            groups.resize(ngroups as usize, 0);
            let _ = unsafe {
                libc::getgrouplist(user_name, primary_gid, groups.as_mut_ptr(), &mut ngroups)
            };
        }
        let count = ngroups.max(0) as usize;
        groups.into_iter().take(count).any(|g| g == target_gid)
    }

    fn is_uid_authorized(uid: u32, pkexec_uid: Option<u32>) -> bool {
        if uid == 0 || pkexec_uid == Some(uid) {
            return true;
        }
        for group in ["wheel", "sudo"] {
            if let Some(gid) = lookup_group_gid(group) {
                if is_uid_in_group(uid, gid) {
                    return true;
                }
            }
        }
        false
    }

    fn configure_socket_permissions(socket_path: &Path, pkexec_uid: Option<u32>) {
        let admin_gid = lookup_group_gid("wheel").or_else(|| lookup_group_gid("sudo"));
        let c_path = CString::new(socket_path.to_string_lossy().as_bytes()).ok();

        if let (Some(gid), Some(cp)) = (admin_gid, c_path.as_ref()) {
            let _ = unsafe { libc::chown(cp.as_ptr(), 0, gid) };
            let pkexec_covered = pkexec_uid.is_none_or(|uid| uid == 0 || is_uid_in_group(uid, gid));
            let mode = if pkexec_covered { 0o660 } else { 0o666 };
            let _ = fs::set_permissions(socket_path, fs::Permissions::from_mode(mode));
            return;
        }

        // Fallback when neither `wheel` nor `sudo` group exists: allow connect and rely
        // strictly on SO_PEERCRED UID verification in `handle_client`.
        let _ = fs::set_permissions(socket_path, fs::Permissions::from_mode(0o666));
    }

    fn peer_uid(stream: &UnixStream) -> Option<u32> {
        let mut cred = libc::ucred {
            pid: 0,
            uid: u32::MAX,
            gid: u32::MAX,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        (rc == 0).then_some(cred.uid)
    }

    fn handle_client(
        mut stream: UnixStream,
        fans: Arc<Mutex<HashMap<String, FanCurveState>>>,
        pkexec_uid: Option<u32>,
    ) {
        let authorized = peer_uid(&stream).is_some_and(|uid| is_uid_authorized(uid, pkexec_uid));
        if !authorized {
            let resp = RpcResponse::Error {
                message: "Permission denied: peer UID is not in wheel/sudo".into(),
            };
            if let Ok(mut out) = serde_json::to_string(&resp) {
                out.push('\n');
                let _ = stream.write_all(out.as_bytes());
                let _ = stream.flush();
            }
            return;
        }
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

    fn dispatch(req: RpcRequest, fans: &Arc<Mutex<HashMap<String, FanCurveState>>>) -> RpcResponse {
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
            RpcRequest::ApplyFanCurve { gpu_id, fan_curve } => {
                match apply_fan_curve_hw(&gpu_id, &fan_curve, fans) {
                    Ok(message) => RpcResponse::Applied { message },
                    Err(message) => RpcResponse::Error { message },
                }
            }
            RpcRequest::ResetFan { gpu_id } => match reset_fan_hw(&gpu_id, fans) {
                Ok(message) => RpcResponse::Applied { message },
                Err(message) => RpcResponse::Error { message },
            },
            RpcRequest::ResetGpu { gpu_id } => match reset_gpu_hw(&gpu_id, fans) {
                Ok(message) => RpcResponse::Applied { message },
                Err(message) => RpcResponse::Error { message },
            },
            RpcRequest::StartAutoTune { gpu_id, config } => run_autotune_hw(&gpu_id, &config, fans),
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

    fn apply_fan_curve_hw(
        gpu_id: &str,
        curve: &FanCurveConfig,
        fans: &Arc<Mutex<HashMap<String, FanCurveState>>>,
    ) -> Result<String, String> {
        let limits = query_hardware_limits(gpu_id)?;
        let probe_profile = GpuTuningProfile {
            gpu_id: gpu_id.to_string(),
            fan_curve: Some(curve.clone()),
            ..Default::default()
        };
        validate_profile(&probe_profile, &limits).map_err(|e| e.to_string())?;

        if !curve.enabled {
            return reset_fan_hw(gpu_id, fans);
        }

        if let Some((_device_dir, hwmon_dir)) = resolve_drm_paths(gpu_id) {
            let hw = hwmon_dir
                .filter(|d| d.join("pwm1").exists())
                .ok_or_else(|| format!("Hardware PWM fan control not exposed for {gpu_id}"))?;
            // Immediately apply initial curve point so invalid permissions fail upfront.
            let temp_c = read_temp_c(&hw.join("temp1_input")).unwrap_or(55.0);
            let target_pct = evaluate_fan_curve(curve, temp_c, None, None);
            let pwm_raw = ((target_pct as f64 / 100.0) * 255.0)
                .round()
                .clamp(0.0, 255.0) as u32;
            fs::write(hw.join("pwm1_enable"), "1\n")
                .map_err(|e| format!("Failed enabling manual PWM fan control: {e}"))?;
            fs::write(hw.join("pwm1"), format!("{pwm_raw}\n"))
                .map_err(|e| format!("Failed writing pwm1: {e}"))?;
            if let Ok(mut map) = fans.lock() {
                map.insert(
                    gpu_id.to_string(),
                    FanCurveState {
                        target: FanTarget::Hwmon(hw),
                        curve: curve.clone(),
                        last_temp_c: Some(temp_c),
                        last_pwm: Some(target_pct),
                    },
                );
            }
            return Ok(format!(
                "Applied AMD fan curve ({target_pct}% at {temp_c:.0}°C)"
            ));
        }

        if let Some(idx_str) = gpu_id.strip_prefix("nvml:") {
            let index: u32 = idx_str
                .parse()
                .map_err(|_| format!("Invalid NVML index: {gpu_id}"))?;
            let nvml = nvml_wrapper::Nvml::init().map_err(|e| format!("NVML init failed: {e}"))?;
            let dev = nvml
                .device_by_index(index)
                .map_err(|e| format!("NVML device {index} not found: {e}"))?;
            let ext = NvmlExt::load()
                .ok_or_else(|| "Failed to load libnvidia-ml symbols for fan control".to_string())?;
            let num_fans = dev.num_fans().unwrap_or(1).max(1);
            let temp_c = dev
                .temperature(nvml_wrapper::enum_wrappers::device::TemperatureSensor::Gpu)
                .map(|t| t as f64)
                .unwrap_or(55.0);
            let target_pct = evaluate_fan_curve(curve, temp_c, None, None);
            for fan_idx in 0..num_fans {
                ext.set_fan_pct(&dev, fan_idx, target_pct)?;
            }
            if let Ok(mut map) = fans.lock() {
                map.insert(
                    gpu_id.to_string(),
                    FanCurveState {
                        target: FanTarget::Nvml { index, num_fans },
                        curve: curve.clone(),
                        last_temp_c: Some(temp_c),
                        last_pwm: Some(target_pct),
                    },
                );
            }
            return Ok(format!(
                "Applied NVIDIA fan curve ({target_pct}% at {temp_c:.0}°C, {num_fans} fan(s))"
            ));
        }

        Err(format!("Unsupported GPU target for fan control: {gpu_id}"))
    }

    fn reset_fan_hw(
        gpu_id: &str,
        fans: &Arc<Mutex<HashMap<String, FanCurveState>>>,
    ) -> Result<String, String> {
        if let Ok(mut map) = fans.lock() {
            if let Some(prev) = map.remove(gpu_id) {
                restore_fan_target_auto(&prev.target);
                return Ok(format!(
                    "Restored automatic hardware fan control for {gpu_id}"
                ));
            }
        }
        if let Some((_device_dir, Some(hw))) = resolve_drm_paths(gpu_id) {
            if hw.join("pwm1_enable").exists() {
                let _ = fs::write(hw.join("pwm1_enable"), "2\n");
            }
            return Ok(format!(
                "Restored automatic hardware fan control for {gpu_id}"
            ));
        }
        if let Some(idx_str) = gpu_id.strip_prefix("nvml:") {
            let index: u32 = idx_str
                .parse()
                .map_err(|_| format!("Invalid NVML index: {gpu_id}"))?;
            if let (Ok(nvml), Some(ext)) = (nvml_wrapper::Nvml::init(), NvmlExt::load()) {
                if let Ok(dev) = nvml.device_by_index(index) {
                    let num_fans = dev.num_fans().unwrap_or(1).max(1);
                    for fan_idx in 0..num_fans {
                        let _ = ext.reset_fan_auto(&dev, fan_idx);
                    }
                }
            }
            return Ok(format!(
                "Restored automatic hardware fan control for {gpu_id}"
            ));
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
            let mut applied = Vec::new();
            let mut notes = Vec::new();
            if let (Some(power_w), Some(hw)) = (profile.power_limit_w, hwmon_dir.as_ref()) {
                let microwatts = (power_w * 1_000_000.0).round() as u64;
                fs::write(hw.join("power1_cap"), format!("{microwatts}\n"))
                    .map_err(|e| format!("Failed writing power1_cap: {e}"))?;
                applied.push(format!("power {power_w:.0} W"));
            }
            let od_cmds = build_amd_od_commands(profile);
            if !od_cmds.is_empty() {
                let od_path = device_dir.join("pp_od_clk_voltage");
                if !od_path.exists() {
                    notes.push(
                        "AMD OverDrive (pp_od_clk_voltage) unavailable — enable amdgpu.ppfeaturemask=0xffffffff"
                            .to_string(),
                    );
                } else {
                    for cmd in &od_cmds {
                        fs::write(&od_path, format!("{cmd}\n")).map_err(|e| {
                            format!("Failed writing pp_od_clk_voltage ({cmd}): {e}")
                        })?;
                    }
                    applied.push("V/F & OverDrive".to_string());
                }
            }
            if let Some(curve) = &profile.fan_curve {
                match apply_fan_curve_hw(&profile.gpu_id, curve, fans) {
                    Ok(_) => applied.push(if curve.enabled {
                        "fan curve".to_string()
                    } else {
                        "fan auto".to_string()
                    }),
                    Err(e) => notes.push(e),
                }
            }
            if applied.is_empty() && !notes.is_empty() {
                return Err(notes.join("; "));
            }
            let summary = if notes.is_empty() {
                format!("Applied AMD {}: {}", profile.gpu_id, applied.join(", "))
            } else {
                format!(
                    "Applied AMD {} ({}); Note: {}",
                    profile.gpu_id,
                    applied.join(", "),
                    notes.join("; ")
                )
            };
            return Ok(summary);
        }

        if let Some(idx_str) = profile.gpu_id.strip_prefix("nvml:") {
            let index: u32 = idx_str
                .parse()
                .map_err(|_| format!("Invalid NVML index: {}", profile.gpu_id))?;
            let nvml = nvml_wrapper::Nvml::init().map_err(|e| format!("NVML init failed: {e}"))?;
            let mut device = nvml
                .device_by_index(index)
                .map_err(|e| format!("NVML device {index} not found: {e}"))?;
            let ext = NvmlExt::load();
            let mut applied = Vec::new();
            let mut notes = Vec::new();

            if let Some(power_w) = profile.power_limit_w {
                let mw = (power_w * 1000.0).round() as u32;
                device
                    .set_power_management_limit(mw)
                    .map_err(|e| format!("NVML set_power_management_limit failed: {e}"))?;
                applied.push(format!("power {power_w:.0} W"));
            }
            if let Some(core_off) = profile.core_clock_offset_mhz {
                if let Some(ref ext_api) = ext {
                    match ext_api.set_core_offset(&device, core_off) {
                        Ok(()) => applied.push(format!("core {core_off:+} MHz")),
                        Err(e) => notes.push(e),
                    }
                } else if core_off != 0 {
                    notes.push("Core clock offset symbol unavailable in driver".to_string());
                }
            }
            if let Some(mem_off) = profile.mem_clock_offset_mhz {
                if let Some(ref ext_api) = ext {
                    match ext_api.set_mem_offset(&device, mem_off) {
                        Ok(()) => applied.push(format!("mem {mem_off:+} MHz")),
                        Err(e) => notes.push(e),
                    }
                } else if mem_off != 0 {
                    notes.push("Memory clock offset symbol unavailable in driver".to_string());
                }
            }
            if let Some(max_c) = profile.locked_core_max_mhz {
                let min_c = profile.locked_core_min_mhz.unwrap_or(210).min(max_c);
                device
                    .set_gpu_locked_clocks(
                        nvml_wrapper::enums::device::GpuLockedClocksSetting::Numeric {
                            min_clock_mhz: min_c,
                            max_clock_mhz: max_c,
                        },
                    )
                    .map_err(|e| format!("NVML set_gpu_locked_clocks failed: {e}"))?;
                applied.push(format!("VF cap {max_c} MHz"));
            } else {
                let _ = device.reset_gpu_locked_clocks();
                applied.push("VF cap auto".to_string());
            }
            if let Some(curve) = &profile.fan_curve {
                match apply_fan_curve_hw(&profile.gpu_id, curve, fans) {
                    Ok(_) => applied.push(if curve.enabled {
                        "fan curve".to_string()
                    } else {
                        "fan auto".to_string()
                    }),
                    Err(e) => notes.push(e),
                }
            }
            let summary = if notes.is_empty() {
                format!("Applied NVIDIA {}: {}", profile.gpu_id, applied.join(", "))
            } else {
                format!(
                    "Applied NVIDIA {} ({}); Note: {}",
                    profile.gpu_id,
                    applied.join(", "),
                    notes.join("; ")
                )
            };
            return Ok(summary);
        }

        Err(format!("Unsupported GPU target: {}", profile.gpu_id))
    }

    fn reset_gpu_hw(
        gpu_id: &str,
        fans: &Arc<Mutex<HashMap<String, FanCurveState>>>,
    ) -> Result<String, String> {
        let _ = reset_fan_hw(gpu_id, fans);
        if let Some((device_dir, hwmon_dir)) = resolve_drm_paths(gpu_id) {
            if let Some(hw) = hwmon_dir {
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
            if let Some(ext) = NvmlExt::load() {
                let _ = ext.set_core_offset(&device, 0);
                let _ = ext.set_mem_offset(&device, 0);
            }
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
        // On NVIDIA (no direct mV offset), Auto-UV uses core clock offset + flat cap UV strategy.
        let mut effective_cfg = config.clone();
        let mut base = GpuTuningProfile {
            gpu_id: gpu_id.to_string(),
            ..Default::default()
        };
        if !limits.supports_voltage_offset
            && effective_cfg.mode == voltix::gpu_tuning::AutoTuneMode::Undervolt
        {
            effective_cfg.mode = voltix::gpu_tuning::AutoTuneMode::Overclock;
            effective_cfg.step_mhz = 15;
            base.core_clock_offset_mhz = Some(0);
        }
        let expected_checksum = compute_stability_checksum(0x564F_4C54_4958, 250_000);
        let report = run_stepped_autotune(
            &base,
            &limits,
            &effective_cfg,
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
