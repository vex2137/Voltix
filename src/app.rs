use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::localization::{resolve_locale, Localizer};
use crate::models::history::BoundedHistory;
use crate::models::metrics::{MetricStatus, MetricValue};
use crate::models::telemetry::{
    CpuTelemetry, CpuUtilizationScope, GpuTelemetry, MemoryTelemetry, StorageDeviceTelemetry,
    TelemetrySnapshot,
};
use crate::monitoring::MonitoringEngine;
use crate::platform::detect_system_dark_mode;
use crate::settings::{LanguagePreference, TemperatureUnit, ThemePreference, UserSettings};
use crate::utils::format::{
    format_bytes_binary, format_frequency_mhz, format_temperature, format_uptime_compact,
};

slint::include_modules!();

const HISTORY_CAPACITY: usize = 240;
const CHART_WINDOW: Duration = Duration::from_secs(60);
const CHART_VIEWBOX_W: f64 = 600.0;
const CHART_VIEWBOX_H: f64 = 140.0;

#[derive(Default)]
struct RenderCache {
    cpu_line: String,
    cpu_area: String,
    cpu_has: Option<bool>,
    ram_line: String,
    ram_area: String,
    ram_has: Option<bool>,
    gpu_line: String,
    gpu_area: String,
    gpu_has: Option<bool>,
    gpu_empty: String,
    sys_gpus: Option<Vec<(String, String, String)>>,
}

struct SharedState {
    shutdown: bool,
    settings: UserSettings,
    config_path: Option<PathBuf>,
    localizer: Localizer,
    selected_gpu_index: usize,
    latest_snapshot: Option<TelemetrySnapshot>,
    last_cpu_scope: CpuUtilizationScope,
    cpu_history: BoundedHistory,
    ram_history: BoundedHistory,
    gpu_histories: HashMap<String, BoundedHistory>,
    render_cache: RenderCache,
    process_cache: crate::process_ui::ProcessUiCache,
    selected_process: Option<crate::monitoring::processes::ProcessKey>,
    force_process_refresh: bool,
    tuning_gpu_id: Option<String>,
    control_gpu_id: Option<String>,
    control_histories: Vec<BoundedHistory>,
    control_chart_stamp: Option<(
        std::time::Instant,
        i32,
        i32,
        crate::localization::LocaleCode,
        i32,
    )>,
}

// Histories for disconnected devices are useless once they leave the chart
// window. Keeping them forever would grow the map across GPU hotplug events.
fn prune_stale_gpu_histories(
    histories: &mut HashMap<String, BoundedHistory>,
    now: std::time::Instant,
) {
    let retention = CHART_WINDOW + Duration::from_secs(5);
    histories.retain(|_, history| {
        history
            .samples()
            .back()
            .is_some_and(|last| now.saturating_duration_since(last.timestamp) <= retention)
    });
}

#[cfg(target_os = "linux")]
fn format_tuning_rpc_error(
    err: crate::gpu_tuning::client::RpcClientError,
    loc: &Localizer,
) -> String {
    use crate::gpu_tuning::client::RpcClientError;
    let sock = crate::gpu_tuning::DEFAULT_SOCKET_PATH;
    match err {
        RpcClientError::PermissionDenied(_) => loc.tr("gpu_tuning_eperm").replace("{socket}", sock),
        RpcClientError::Unavailable(_) => {
            let key = if crate::platform::is_flatpak() {
                "gpu_tuning_flatpak_unavailable"
            } else {
                "gpu_tuning_unavailable"
            };
            loc.tr(key).replace("{socket}", sock)
        }
        RpcClientError::Protocol(msg) => msg,
    }
}

fn is_writable_dir(path: &std::path::Path) -> bool {
    if !path.is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        if let Ok(c_path) = std::ffi::CString::new(path.to_string_lossy().as_bytes()) {
            return unsafe { libc::access(c_path.as_ptr(), libc::W_OK) } == 0;
        }
        false
    }
    #[cfg(not(unix))]
    {
        std::fs::metadata(path)
            .map(|m| !m.permissions().readonly())
            .unwrap_or(false)
    }
}

fn collect_writable_bench_mounts(
    storage: &[crate::models::telemetry::StorageDeviceTelemetry],
) -> Vec<SharedString> {
    let mut mounts: Vec<String> = Vec::new();
    let mut push_unique = |p: &std::path::Path| {
        if is_writable_dir(p) {
            let s = p.to_string_lossy().into_owned();
            if !mounts.iter().any(|existing| existing == &s) {
                mounts.push(s);
            }
        }
    };

    for d in storage {
        push_unique(std::path::Path::new(&d.mount_point));
    }
    if let Some(home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
    {
        push_unique(&home);
    }
    push_unique(&std::env::temp_dir());

    mounts.into_iter().map(SharedString::from).collect()
}

pub(crate) fn update_vec_model<T: Clone + PartialEq + 'static>(model: ModelRc<T>, items: Vec<T>) {
    if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<T>>() {
        // Keep the existing model and its unchanged rows alive. A full reset causes
        // Slint to rebuild every repeated component, even when one value changed.
        let old_count = vec_model.row_count();
        let new_count = items.len();
        for (index, item) in items.into_iter().enumerate() {
            if index >= old_count {
                vec_model.push(item);
            } else if vec_model.row_data(index).as_ref() != Some(&item) {
                vec_model.set_row_data(index, item);
            }
        }
        for index in (new_count..old_count).rev() {
            vec_model.remove(index);
        }
    }
}

/// Shared by the Android entry point and headless mobile interaction tests.
pub fn configure_platform_window(window: &AppWindow, android: bool) {
    window.set_android_platform(android);
    window.set_build_short(format!("R2.1 · {}", &crate::build_info::SOURCE_COMMIT[..7]).into());
    window.set_build_identifier(crate::build_info::BUILD_IDENTIFIER.into());
    window.set_source_commit(crate::build_info::SOURCE_COMMIT.into());
}

pub fn run(config_override: Option<PathBuf>) -> Result<(), slint::PlatformError> {
    crate::diagnostics::mark("application initialization begins");
    let config_path = config_override.or_else(UserSettings::config_file_path);
    let settings = UserSettings::load_or_default(config_path.as_deref());
    let locale = resolve_locale(settings.language);
    let localizer = Localizer::new(locale);

    let window = AppWindow::new()?;
    configure_platform_window(&window, cfg!(target_os = "android"));
    window.set_cc_summaries(ModelRc::new(VecModel::default()));
    window.set_cc_performance(ModelRc::new(VecModel::default()));
    window.set_cc_network(ModelRc::new(VecModel::default()));
    window.set_cc_disks(ModelRc::new(VecModel::default()));
    window.set_cc_sensors(ModelRc::new(VecModel::default()));
    window.set_desktop_sensor_groups(ModelRc::new(VecModel::default()));
    window.set_cc_system(ModelRc::new(VecModel::default()));
    window.set_cc_diagnostics(ModelRc::new(VecModel::default()));
    window.set_cc_permission_rows(ModelRc::new(VecModel::default()));
    window.set_cc_gpu_diagnostic_rows(ModelRc::new(VecModel::default()));
    window.set_cc_platform_diagnostic_rows(ModelRc::new(VecModel::default()));
    window.set_cc_detail_rows(ModelRc::new(VecModel::default()));
    window.set_proc_rows(ModelRc::new(VecModel::default()));
    window.set_proc_summaries(ModelRc::new(VecModel::default()));
    window.set_proc_detail_rows(ModelRc::new(VecModel::default()));
    window.set_bench_mounts(ModelRc::new(VecModel::default()));
    window.set_bench_results(ModelRc::new(VecModel::default()));
    update_vec_model(
        window.get_bench_mounts(),
        collect_writable_bench_mounts(&[]),
    );
    window.set_bench_mount_index(0);
    window.set_cc_export_directory(
        config_path
            .as_ref()
            .and_then(|p| p.parent())
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| std::env::temp_dir().display().to_string())
            .into(),
    );
    let caps = crate::platform::PlatformCapabilities::current();
    window.set_cap_can_tune_gpu(caps.can_tune_gpu);
    window.set_cap_can_kill_processes(caps.can_kill_processes);
    window.set_cap_has_per_process_cpu(caps.has_per_process_cpu);
    window.set_cap_has_mangohud(caps.has_mangohud_studio);
    window.set_cap_can_benchmark(caps.has_benchmarks);
    window.set_cc_updating(true);
    window.set_current_page(settings.last_page);
    window.set_cc_settings_category(if settings.last_page == 11 {
        3
    } else if cfg!(target_os = "android") && settings.last_page != 6 {
        -1
    } else {
        settings.settings_category
    });
    window.set_cc_chart_source(settings.history_source);
    window.set_cc_chart_range(settings.history_range);
    window.set_cc_sort(settings.process_sort);
    window.set_proc_descending(settings.process_descending);
    window.set_proc_quick(settings.process_quick_filter);
    window.set_proc_own(settings.process_own_user);
    window.set_proc_hide_kernel(settings.process_hide_kernel_threads);
    window.set_cc_updating(false);
    #[cfg(target_os = "linux")]
    slint::set_xdg_app_id(if crate::platform::is_flatpak() {
        "io.github.vex2137.Voltix"
    } else {
        "voltix"
    })?;
    #[cfg(target_os = "linux")]
    {
        let root = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")));
        if let Some(root) = root {
            let mut manager = crate::mangohud::Manager::new(root);
            update_mangohud_manager(&window, &manager);
            let weak = window.as_weak();
            type Action = (String, String, String, String, bool);
            let (sender, receiver) = std::sync::mpsc::channel::<Action>();
            // One worker preserves user action order without blocking the GUI on I/O.
            std::thread::spawn(move || {
                for (action, name, path, content, confirmed) in receiver {
                    manager.status = manager
                        .action(&action, &name, &path, &content, confirmed)
                        .unwrap_or_else(|e| format!("Error: {e}"));
                    let snapshot = manager.clone();
                    let weak = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(win) = weak.upgrade() {
                            update_mangohud_manager(&win, &snapshot);
                        }
                    });
                }
            });
            window.on_manage_mangohud(move |action, name, path, content, confirmed| {
                let _ = sender.send((
                    action.to_string(),
                    name.to_string(),
                    path.to_string(),
                    content.to_string(),
                    confirmed,
                ));
            });
        }
    }
    window.set_overlay_linux(cfg!(target_os = "linux"));
    window.set_overlay_detected(crate::overlay::mangohud_available());
    crate::diagnostics::mark("Slint component initialized (not presented)");
    if crate::diagnostics::enabled() {
        let mut recorded = false;
        if window
            .window()
            .set_rendering_notifier(move |state, _| {
                if !recorded && matches!(state, slint::RenderingState::AfterRendering) {
                    recorded = true;
                    crate::diagnostics::mark("first frame rendered (before presentation)");
                }
            })
            .is_err()
        {
            crate::diagnostics::mark("rendering notifier unavailable for this backend");
        }
    }

    window.set_cpu_core_rows(ModelRc::from(Rc::new(VecModel::default())));
    window.set_gpus(ModelRc::from(Rc::new(VecModel::default())));
    window.set_disks(ModelRc::from(Rc::new(VecModel::default())));
    window.set_system_gpus(ModelRc::from(Rc::new(VecModel::default())));

    let shared = Arc::new(Mutex::new(SharedState {
        shutdown: false,
        settings: settings.clone(),
        config_path: config_path.clone(),
        localizer,
        selected_gpu_index: 0,
        latest_snapshot: None,
        last_cpu_scope: CpuUtilizationScope::Unavailable,
        cpu_history: BoundedHistory::new(HISTORY_CAPACITY),
        ram_history: BoundedHistory::new(HISTORY_CAPACITY),
        gpu_histories: HashMap::new(),
        render_cache: RenderCache::default(),
        process_cache: Default::default(),
        selected_process: None,
        force_process_refresh: false,
        tuning_gpu_id: None,
        control_gpu_id: None,
        control_histories: (0..10).map(|_| BoundedHistory::new(901)).collect(),
        control_chart_stamp: None,
    }));
    let condvar = Arc::new(Condvar::new());

    // Apply initial settings, theme, and translations
    if let Ok(mut state) = shared.lock() {
        apply_theme_to_window(&window, state.settings.theme);
        apply_i18n_to_window(&window, &state.localizer);
        apply_settings_to_window(&window, &state.settings, state.config_path.as_deref());
        window.set_cpu_header_label(SharedString::from(state.localizer.tr("header_cpu_short")));
        window.set_dash_cpu_card_label(SharedString::from(state.localizer.tr("dash_cpu_card")));
        window.set_dash_cpu_chart_title(SharedString::from(state.localizer.tr("dash_cpu_history")));
        window.set_cpu_chart_title(SharedString::from(state.localizer.tr("cpu_history_title")));
        window.set_selected_gpu(empty_gpu_item(&state.localizer));
        let sampling_msg = state.localizer.tr("status_sampling").to_string();
        window.set_gpu_chart_empty_text(SharedString::from(sampling_msg.as_str()));
        state.render_cache.gpu_empty = sampling_msg;
    }

    {
        let shared_c = shared.clone();
        let weak = window.as_weak();
        window.on_change_interface(move |mode| {
            if let (Ok(mut state), Some(win)) = (shared_c.lock(), weak.upgrade()) {
                state.settings.interface_mode = match mode {
                    1 => crate::settings::InterfaceMode::Professional,
                    2 => crate::settings::InterfaceMode::Gaming,
                    _ => crate::settings::InterfaceMode::Modern,
                };
                persist_settings(&state);
                apply_settings_to_window(&win, &state.settings, state.config_path.as_deref());
                render_snapshot_to_window(&win, &mut state);
            }
        });
    }
    {
        let shared_c = shared.clone();
        let weak = window.as_weak();
        window.on_change_accent(move |index| {
            if let (Ok(mut state), Some(win)) = (shared_c.lock(), weak.upgrade()) {
                state.settings.accent = index.clamp(0, 3) as u8;
                state.settings.palette = crate::settings::PalettePreset::VoltixDefault;
                persist_settings(&state);
                apply_settings_to_window(&win, &state.settings, state.config_path.as_deref());
            }
        });
    }

    {
        let shared_c = shared.clone();
        let weak = window.as_weak();
        window.on_change_palette(move |index| {
            if let (Ok(mut state), Some(win)) = (shared_c.lock(), weak.upgrade()) {
                state.settings.palette = match index {
                    1 => crate::settings::PalettePreset::Cyberpunk,
                    2 => crate::settings::PalettePreset::Emerald,
                    3 => crate::settings::PalettePreset::Minimal,
                    4 => crate::settings::PalettePreset::Custom,
                    _ => crate::settings::PalettePreset::VoltixDefault,
                };
                // Built-in palettes describe dark surfaces. Default restores the
                // existing theme preference rather than silently changing it.
                win.set_custom_theme_status(SharedString::default());
                win.set_custom_theme_source(SharedString::default());
                persist_settings(&state);
                apply_settings_to_window(&win, &state.settings, state.config_path.as_deref());
            }
        });
    }

    {
        let shared_c = shared.clone();
        let condvar_c = condvar.clone();
        let weak = window.as_weak();
        window.on_page_changed(move || {
            if let (Ok(mut state), Some(win)) = (shared_c.lock(), weak.upgrade()) {
                let previous = state.settings.clone();
                win.set_cc_updating(true);
                if win.get_current_page() == 14 {
                    win.set_current_page(6);
                    win.set_cc_settings_category(4);
                }
                if win.get_current_page() == 11 {
                    win.set_cc_settings_category(3);
                }
                let entering_processes =
                    state.settings.last_page != 10 && win.get_current_page() == 10;
                if state.settings.last_page != win.get_current_page() {
                    if win.get_current_page() == 8 {
                        win.set_cc_chart_source(7);
                    }
                    if win.get_current_page() == 7 {
                        win.set_cc_chart_source(3);
                    }
                }
                state.settings.last_page = win.get_current_page();
                state.settings.settings_category = win.get_cc_settings_category();
                win.set_cc_updating(false);
                if previous != state.settings {
                    persist_settings(&state);
                }
                if entering_processes {
                    state.force_process_refresh = true;
                    condvar_c.notify_all();
                }
                state.control_chart_stamp = None;
                render_snapshot_to_window(&win, &mut state);
            }
        });
    }

    {
        let shared_c = shared.clone();
        let weak = window.as_weak();
        window.on_cc_options_changed(move || {
            if let (Ok(mut state), Some(win)) = (shared_c.lock(), weak.upgrade()) {
                let previous = state.settings.clone();
                state.settings.history_source = win.get_cc_chart_source().clamp(0, 9);
                state.settings.history_range = win.get_cc_chart_range().clamp(0, 2);
                state.settings.process_sort = win.get_cc_sort().clamp(0, 3);
                state.settings.process_descending = win.get_proc_descending();
                state.settings.process_quick_filter = win.get_proc_quick().clamp(0, 2);
                state.settings.process_own_user = win.get_proc_own();
                state.settings.process_hide_kernel_threads = win.get_proc_hide_kernel();
                state.selected_process = crate::monitoring::processes::ProcessKey::decode(
                    win.get_proc_selected().as_str(),
                );
                if previous != state.settings {
                    persist_settings(&state);
                }
                state.control_chart_stamp = None;
                render_snapshot_to_window(&win, &mut state);
            }
        });
    }
    {
        let shared_c = shared.clone();
        let condvar_c = condvar.clone();
        let weak = window.as_weak();
        window.on_proc_terminate(move |encoded| {
            if let (Ok(mut state), Some(win)) = (shared_c.lock(), weak.upgrade()) {
                let loc = &state.localizer;
                match crate::monitoring::processes::ProcessKey::decode(encoded.as_str()) {
                    Some(key) => match crate::monitoring::processes::terminate_process(key) {
                        Ok(()) => {
                            win.set_proc_action_error(false);
                            win.set_proc_action_status(
                                format!("{} {}.", loc.tr("proc_sent_term"), key.pid).into(),
                            );
                            state.force_process_refresh = true;
                            condvar_c.notify_all();
                        }
                        Err(err) => {
                            win.set_proc_action_error(true);
                            win.set_proc_action_status(
                                crate::process_ui::format_action_error(err, loc).into(),
                            );
                        }
                    },
                    None => {
                        win.set_proc_action_error(true);
                        win.set_proc_action_status(loc.tr("proc_err_not_found").into());
                    }
                }
            }
        });
    }
    {
        let shared_c = shared.clone();
        let condvar_c = condvar.clone();
        let weak = window.as_weak();
        window.on_proc_kill(move |encoded| {
            if let (Ok(mut state), Some(win)) = (shared_c.lock(), weak.upgrade()) {
                let loc = &state.localizer;
                match crate::monitoring::processes::ProcessKey::decode(encoded.as_str()) {
                    Some(key) => match crate::monitoring::processes::kill_process(key) {
                        Ok(()) => {
                            win.set_proc_action_error(false);
                            win.set_proc_action_status(
                                format!("{} {}.", loc.tr("proc_sent_kill"), key.pid).into(),
                            );
                            state.force_process_refresh = true;
                            condvar_c.notify_all();
                        }
                        Err(err) => {
                            win.set_proc_action_error(true);
                            win.set_proc_action_status(
                                crate::process_ui::format_action_error(err, loc).into(),
                            );
                        }
                    },
                    None => {
                        win.set_proc_action_error(true);
                        win.set_proc_action_status(loc.tr("proc_err_not_found").into());
                    }
                }
            }
        });
    }
    {
        let shared_c = shared.clone();
        let condvar_c = condvar.clone();
        let weak = window.as_weak();
        window.on_proc_set_nice(move |encoded, nice| {
            if let (Ok(mut state), Some(win)) = (shared_c.lock(), weak.upgrade()) {
                let loc = &state.localizer;
                match crate::monitoring::processes::ProcessKey::decode(encoded.as_str()) {
                    Some(key) => match crate::monitoring::processes::set_process_nice(key, nice) {
                        Ok(()) => {
                            win.set_proc_action_error(false);
                            win.set_proc_action_status(
                                format!(
                                    "{} {:+} (PID {}).",
                                    loc.tr("proc_nice_set"),
                                    nice,
                                    key.pid
                                )
                                .into(),
                            );
                            state.force_process_refresh = true;
                            condvar_c.notify_all();
                        }
                        Err(err) => {
                            win.set_proc_action_error(true);
                            win.set_proc_action_status(
                                crate::process_ui::format_action_error(err, loc).into(),
                            );
                        }
                    },
                    None => {
                        win.set_proc_action_error(true);
                        win.set_proc_action_status(loc.tr("proc_err_not_found").into());
                    }
                }
            }
        });
    }
    window.on_cc_app_settings(|| {
        #[cfg(target_os = "android")]
        crate::platform::android_bridge::request_settings();
    });
    {
        let shared_c = shared.clone();
        let weak = window.as_weak();
        window.on_cc_export(move |directory| {
            let snapshot = shared_c.lock().ok().and_then(|s| s.latest_snapshot.clone());
            let Some(snapshot) = snapshot else {
                if let Some(win) = weak.upgrade() {
                    win.set_cc_export_code("cc_no_snapshot".into());
                    let loc = Localizer::new(crate::localization::LocaleCode::from_locale_tag(
                        win.global::<I18n>().get_locale().as_str(),
                    ));
                    win.set_cc_export_status(loc.tr("cc_no_snapshot").into());
                }
                return;
            };
            if let Some(win) = weak.upgrade() {
                win.set_cc_export_code("cc_export_running".into());
                let loc = Localizer::new(crate::localization::LocaleCode::from_locale_tag(
                    win.global::<I18n>().get_locale().as_str(),
                ));
                win.set_cc_export_status(loc.tr("cc_export_running").into());
            }
            let weak = weak.clone();
            std::thread::spawn(move || {
                let result = crate::control_center::export_json(&snapshot);
                #[cfg(target_os = "android")]
                let result = result.map(|json| {
                    let _ = &directory;
                    crate::platform::android_bridge::export(json);
                    String::new()
                });
                #[cfg(not(target_os = "android"))]
                let result = result.and_then(|json| {
                    crate::control_center::save_export(
                        std::path::Path::new(directory.as_str()),
                        &json,
                    )
                    .map(|p| p.display().to_string())
                });
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(win) = weak.upgrade() {
                        let (key, detail) = match result {
                            Ok(detail) => (
                                if cfg!(target_os = "android") {
                                    "cc_export_choose"
                                } else {
                                    "cc_export_saved"
                                },
                                detail,
                            ),
                            Err(detail) => ("cc_export_failed", detail),
                        };
                        win.set_cc_export_code(key.into());
                        win.set_cc_export_detail(detail.clone().into());
                        let loc = Localizer::new(crate::localization::LocaleCode::from_locale_tag(
                            win.global::<I18n>().get_locale().as_str(),
                        ));
                        win.set_cc_export_status(format!("{}\n{detail}", loc.tr(key)).into());
                    }
                });
            });
        });
    }

    {
        let shared_c = shared.clone();
        let weak = window.as_weak();
        window.on_change_overlay(move |field, value| {
            if let (Ok(mut state), Some(win)) = (shared_c.lock(), weak.upgrade()) {
                let overlay = &mut state.settings.overlay;
                match field {
                    0 => overlay.fps = value != 0,
                    1 => overlay.frametime = value != 0,
                    2 => overlay.cpu = value != 0,
                    3 => overlay.gpu = value != 0,
                    4 => overlay.temperatures = value != 0,
                    5 => overlay.memory = value != 0,
                    6 => overlay.gpu_power = value != 0,
                    7 => overlay.position = crate::overlay::OverlayPosition::from_index(value),
                    8 => overlay.font_size = value.clamp(16, 48) as u8,
                    9 => overlay.opacity = value.clamp(0, 100) as u8,
                    10 => overlay.enabled = value != 0,
                    11 => overlay.opengl_dlsym = value != 0,
                    _ => return,
                }
                win.set_overlay_copy_status("".into());
                persist_settings(&state);
                apply_settings_to_window(&win, &state.settings, state.config_path.as_deref());
            }
        });
    }

    {
        let shared_c = shared.clone();
        let weak = window.as_weak();
        window.on_copy_overlay(move |target| {
            if let (Ok(state), Some(win)) = (shared_c.lock(), weak.upgrade()) {
                let result = state
                    .settings
                    .overlay
                    .launch_options(target.as_str())
                    .and_then(|command| {
                        win.set_overlay_command(command.clone().into());
                        crate::overlay::copy_launch_command(&command)
                    });
                let message = match result {
                    Ok(()) => "Copied to clipboard".to_string(),
                    Err(err) => format!("Could not copy to clipboard: {err}"),
                };
                win.set_overlay_copy_source(message.clone().into());
                let message = state.localizer.diagnostic(&message);
                win.set_overlay_copy_status(message.into());
            }
        });
    }

    {
        let weak = window.as_weak();
        window.on_refresh_overlay(move || {
            if let Some(win) = weak.upgrade() {
                win.set_overlay_detected(crate::overlay::mangohud_available());
            }
        });
    }

    {
        let shared_c = shared.clone();
        let weak = window.as_weak();
        window.on_apply_custom_theme(move |json, save| {
            if let (Ok(mut state), Some(win)) = (shared_c.lock(), weak.upgrade()) {
                let theme = match crate::custom_theme::CustomTheme::from_json(json.as_str()) {
                    Ok(theme) => theme,
                    Err(_) => {
                        win.set_custom_theme_source(
                            "Invalid theme. Check the name, #RRGGBB format and 4.5:1 contrast."
                                .into(),
                        );
                        win.set_custom_theme_status(
                            state
                                .localizer
                                .diagnostic(win.get_custom_theme_source().as_str())
                                .into(),
                        );
                        return;
                    }
                };
                if save != 0 {
                    if !state.settings.saved_themes.contains_key(&theme.name)
                        && state.settings.saved_themes.len() >= 32
                    {
                        win.set_custom_theme_source("Limit of 32 saved themes reached.".into());
                        win.set_custom_theme_status(
                            state
                                .localizer
                                .diagnostic(win.get_custom_theme_source().as_str())
                                .into(),
                        );
                        return;
                    }
                    state
                        .settings
                        .saved_themes
                        .insert(theme.name.clone(), theme.clone());
                }
                state.settings.custom_theme = theme;
                state.settings.palette = crate::settings::PalettePreset::Custom;
                persist_settings(&state);
                apply_settings_to_window(&win, &state.settings, state.config_path.as_deref());
                win.set_custom_theme_source("Theme applied.".into());
                win.set_custom_theme_status(
                    state
                        .localizer
                        .diagnostic(win.get_custom_theme_source().as_str())
                        .into(),
                );
            }
        });
    }
    {
        let shared_c = shared.clone();
        let weak = window.as_weak();
        window.on_load_custom_theme(move |name| {
            if let (Ok(mut state), Some(win)) = (shared_c.lock(), weak.upgrade()) {
                if let Some(theme) = state.settings.saved_themes.get(name.as_str()).cloned() {
                    state.settings.custom_theme = theme;
                    state.settings.palette = crate::settings::PalettePreset::Custom;
                    win.set_custom_theme_status(SharedString::default());
                    win.set_custom_theme_source(SharedString::default());
                    persist_settings(&state);
                    apply_settings_to_window(&win, &state.settings, state.config_path.as_deref());
                }
            }
        });
    }

    // Wire UI callbacks
    {
        let shared_c = shared.clone();
        let weak = window.as_weak();
        window.on_select_gpu(move |idx| {
            if let (Ok(mut state), Some(win)) = (shared_c.lock(), weak.upgrade()) {
                state.selected_gpu_index = idx.max(0) as usize;
                state.control_histories[1] = BoundedHistory::new(901);
                state.control_chart_stamp = None;
                render_snapshot_to_window(&win, &mut state);
            }
        });
    }

    // Privilege-separated GPU Tuning / OC callbacks (never runs GUI as root)
    #[cfg(target_os = "linux")]
    {
        use crate::gpu_tuning::{
            client, default_profiles_path, load_profiles, save_profiles, AutoTuneConfig,
            FanCurveConfig, FanCurvePoint, GpuTuningProfile, RpcRequest, RpcResponse,
            DEFAULT_SOCKET_PATH,
        };

        let build_fan_curve = |win: &AppWindow| -> FanCurveConfig {
            FanCurveConfig {
                enabled: win.get_gpu_tuning_fan_enabled(),
                hysteresis_c: 3,
                points: vec![
                    FanCurvePoint {
                        temp_c: 40,
                        pwm_percent: win.get_gpu_tuning_fan_p1_pwm().clamp(0, 100) as u32,
                    },
                    FanCurvePoint {
                        temp_c: 55,
                        pwm_percent: win.get_gpu_tuning_fan_p2_pwm().clamp(0, 100) as u32,
                    },
                    FanCurvePoint {
                        temp_c: 70,
                        pwm_percent: win.get_gpu_tuning_fan_p3_pwm().clamp(0, 100) as u32,
                    },
                    FanCurvePoint {
                        temp_c: 82,
                        pwm_percent: win.get_gpu_tuning_fan_p4_pwm().clamp(0, 100) as u32,
                    },
                ],
            }
        };

        let build_profile = move |win: &AppWindow| -> GpuTuningProfile {
            let gpu_id = win.get_selected_gpu().id.to_string();
            let is_nvidia = win.get_gpu_tuning_is_nvidia();
            let cap_mhz = win.get_gpu_tuning_vf_max_clock_mhz();
            let locked_core_max_mhz =
                if is_nvidia && win.get_gpu_tuning_vf_cap_enabled() && cap_mhz >= 1200 {
                    Some(cap_mhz as u32)
                } else {
                    None
                };
            let locked_core_min_mhz = locked_core_max_mhz.map(|max_c| 210u32.min(max_c));
            GpuTuningProfile {
                gpu_id,
                power_limit_w: Some(win.get_gpu_tuning_power_w() as f64),
                core_clock_offset_mhz: Some(win.get_gpu_tuning_core_offset_mhz()),
                mem_clock_offset_mhz: Some(win.get_gpu_tuning_mem_offset_mhz()),
                locked_core_min_mhz,
                locked_core_max_mhz,
                voltage_offset_mv: (!is_nvidia).then(|| win.get_gpu_tuning_voltage_offset_mv()),
                fan_curve: Some(build_fan_curve(win)),
                vf_curve: None,
            }
        };

        {
            let shared_c = shared.clone();
            let weak = window.as_weak();
            window.on_gpu_tuning_connect(move || {
                let weak_bg = weak.clone();
                let shared_bg = shared_c.clone();
                let gpu_id = weak
                    .upgrade()
                    .map(|w| w.get_selected_gpu().id.to_string())
                    .unwrap_or_default();
                thread::spawn(move || {
                    let sock = std::path::Path::new(DEFAULT_SOCKET_PATH);
                    if !client::is_daemon_reachable(sock) {
                        match client::launch_daemon_via_pkexec(sock) {
                            Ok(mut child) => {
                                // Wait for pkexec authorization + daemon socket bind (up to 25 s).
                                for _ in 0..100 {
                                    thread::sleep(Duration::from_millis(250));
                                    if client::is_daemon_reachable(sock) {
                                        break;
                                    }
                                    if matches!(child.try_wait(), Ok(Some(_))) {
                                        break;
                                    }
                                }
                            }
                            Err(err) => {
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let (Ok(state), Some(w)) =
                                        (shared_bg.lock(), weak_bg.upgrade())
                                    {
                                        w.set_gpu_tuning_daemon_connected(false);
                                        w.set_gpu_tuning_error(true);
                                        w.set_gpu_tuning_status(
                                            format!(
                                                "{}: {err}",
                                                state.localizer.tr("gpu_tuning_pkexec_failed")
                                            )
                                            .into(),
                                        );
                                    }
                                });
                                return;
                            }
                        }
                    }
                    let resp =
                        client::send_request_typed(sock, &RpcRequest::QueryLimits { gpu_id });
                    let _ = slint::invoke_from_event_loop(move || {
                        if let (Ok(state), Some(w)) = (shared_bg.lock(), weak_bg.upgrade()) {
                            match resp {
                                Ok(RpcResponse::Limits(limits)) => {
                                    w.set_gpu_tuning_daemon_connected(true);
                                    w.set_gpu_tuning_power_min(limits.power_min_w as f32);
                                    w.set_gpu_tuning_power_max(limits.power_max_w as f32);
                                    w.set_gpu_tuning_power_w(limits.power_default_w as f32);
                                    w.set_gpu_tuning_error(false);
                                    w.set_gpu_tuning_status(
                                        state.localizer.tr("gpu_tuning_connected").into(),
                                    );
                                }
                                Ok(RpcResponse::Error { message }) => {
                                    w.set_gpu_tuning_daemon_connected(false);
                                    w.set_gpu_tuning_error(true);
                                    w.set_gpu_tuning_status(message.into());
                                }
                                Err(err) => {
                                    w.set_gpu_tuning_daemon_connected(false);
                                    w.set_gpu_tuning_error(true);
                                    w.set_gpu_tuning_status(
                                        format_tuning_rpc_error(err, &state.localizer).into(),
                                    );
                                }
                                _ => {}
                            }
                        }
                    });
                });
            });
        }
        {
            let shared_c = shared.clone();
            let weak = window.as_weak();
            window.on_gpu_tuning_apply(move || {
                let Some(win) = weak.upgrade() else {
                    return;
                };
                let profile = build_profile(&win);
                let weak_bg = weak.clone();
                let shared_bg = shared_c.clone();
                thread::spawn(move || {
                    let resp = client::send_request_typed(
                        std::path::Path::new(DEFAULT_SOCKET_PATH),
                        &RpcRequest::ApplyProfile { profile },
                    );
                    let _ = slint::invoke_from_event_loop(move || {
                        if let (Ok(state), Some(w)) = (shared_bg.lock(), weak_bg.upgrade()) {
                            match resp {
                                Ok(RpcResponse::Applied { message }) => {
                                    w.set_gpu_tuning_daemon_connected(true);
                                    w.set_gpu_tuning_error(false);
                                    w.set_gpu_tuning_status(message.into());
                                }
                                Ok(RpcResponse::Error { message }) => {
                                    w.set_gpu_tuning_error(true);
                                    w.set_gpu_tuning_status(message.into());
                                }
                                Err(err) => {
                                    w.set_gpu_tuning_error(true);
                                    w.set_gpu_tuning_status(
                                        format_tuning_rpc_error(err, &state.localizer).into(),
                                    );
                                }
                                _ => {}
                            }
                        }
                    });
                });
            });
        }
        {
            let shared_c = shared.clone();
            let weak = window.as_weak();
            window.on_gpu_tuning_fan_apply(move || {
                let Some(win) = weak.upgrade() else {
                    return;
                };
                let gpu_id = win.get_selected_gpu().id.to_string();
                let fan_curve = build_fan_curve(&win);
                let weak_bg = weak.clone();
                let shared_bg = shared_c.clone();
                thread::spawn(move || {
                    let resp = client::send_request_typed(
                        std::path::Path::new(DEFAULT_SOCKET_PATH),
                        &RpcRequest::ApplyFanCurve { gpu_id, fan_curve },
                    );
                    let _ = slint::invoke_from_event_loop(move || {
                        if let (Ok(state), Some(w)) = (shared_bg.lock(), weak_bg.upgrade()) {
                            match resp {
                                Ok(RpcResponse::Applied { message }) => {
                                    w.set_gpu_tuning_daemon_connected(true);
                                    w.set_gpu_tuning_fan_error(false);
                                    w.set_gpu_tuning_fan_status(message.into());
                                }
                                Ok(RpcResponse::Error { message }) => {
                                    w.set_gpu_tuning_fan_error(true);
                                    w.set_gpu_tuning_fan_status(message.into());
                                }
                                Err(err) => {
                                    w.set_gpu_tuning_fan_error(true);
                                    w.set_gpu_tuning_fan_status(
                                        format_tuning_rpc_error(err, &state.localizer).into(),
                                    );
                                }
                                _ => {}
                            }
                        }
                    });
                });
            });
        }
        {
            let shared_c = shared.clone();
            let weak = window.as_weak();
            window.on_gpu_tuning_fan_reset(move || {
                let Some(win) = weak.upgrade() else {
                    return;
                };
                let gpu_id = win.get_selected_gpu().id.to_string();
                let weak_bg = weak.clone();
                let shared_bg = shared_c.clone();
                thread::spawn(move || {
                    let resp = client::send_request_typed(
                        std::path::Path::new(DEFAULT_SOCKET_PATH),
                        &RpcRequest::ResetFan { gpu_id },
                    );
                    let _ = slint::invoke_from_event_loop(move || {
                        if let (Ok(state), Some(w)) = (shared_bg.lock(), weak_bg.upgrade()) {
                            w.set_gpu_tuning_fan_enabled(false);
                            match resp {
                                Ok(RpcResponse::Applied { message }) => {
                                    w.set_gpu_tuning_daemon_connected(true);
                                    w.set_gpu_tuning_fan_error(false);
                                    w.set_gpu_tuning_fan_status(message.into());
                                }
                                Ok(RpcResponse::Error { message }) => {
                                    w.set_gpu_tuning_fan_error(true);
                                    w.set_gpu_tuning_fan_status(message.into());
                                }
                                Err(err) => {
                                    w.set_gpu_tuning_fan_error(true);
                                    w.set_gpu_tuning_fan_status(
                                        format_tuning_rpc_error(err, &state.localizer).into(),
                                    );
                                }
                                _ => {}
                            }
                        }
                    });
                });
            });
        }
        {
            let shared_c = shared.clone();
            let weak = window.as_weak();
            window.on_gpu_tuning_reset(move || {
                let Some(win) = weak.upgrade() else {
                    return;
                };
                let gpu_id = win.get_selected_gpu().id.to_string();
                let weak_bg = weak.clone();
                let shared_bg = shared_c.clone();
                thread::spawn(move || {
                    let resp = client::send_request_typed(
                        std::path::Path::new(DEFAULT_SOCKET_PATH),
                        &RpcRequest::ResetGpu { gpu_id },
                    );
                    let _ = slint::invoke_from_event_loop(move || {
                        if let (Ok(state), Some(w)) = (shared_bg.lock(), weak_bg.upgrade()) {
                            w.set_gpu_tuning_core_offset_mhz(0);
                            w.set_gpu_tuning_mem_offset_mhz(0);
                            w.set_gpu_tuning_voltage_offset_mv(0);
                            w.set_gpu_tuning_fan_enabled(false);
                            w.set_gpu_tuning_vf_cap_enabled(false);
                            match resp {
                                Ok(RpcResponse::Applied { message }) => {
                                    w.set_gpu_tuning_error(false);
                                    w.set_gpu_tuning_status(message.into());
                                }
                                Ok(RpcResponse::Error { message }) => {
                                    w.set_gpu_tuning_error(true);
                                    w.set_gpu_tuning_status(message.into());
                                }
                                Err(err) => {
                                    w.set_gpu_tuning_error(true);
                                    w.set_gpu_tuning_status(
                                        format_tuning_rpc_error(err, &state.localizer).into(),
                                    );
                                }
                                _ => {}
                            }
                        }
                    });
                });
            });
        }
        {
            let shared_c = shared.clone();
            let weak = window.as_weak();
            window.on_gpu_tuning_save(move || {
                let Some(win) = weak.upgrade() else {
                    return;
                };
                let profile = build_profile(&win);
                if let (Ok(state), Some(path)) = (shared_c.lock(), default_profiles_path()) {
                    let mut map = load_profiles(&path);
                    map.insert(profile.gpu_id.clone(), profile);
                    match save_profiles(&path, &map) {
                        Ok(()) => {
                            win.set_gpu_tuning_error(false);
                            win.set_gpu_tuning_status(
                                format!(
                                    "{} {}",
                                    state.localizer.tr("gpu_tuning_saved"),
                                    path.display()
                                )
                                .into(),
                            );
                        }
                        Err(err) => {
                            win.set_gpu_tuning_error(true);
                            win.set_gpu_tuning_status(
                                format!("{}: {err}", state.localizer.tr("gpu_tuning_save_failed"))
                                    .into(),
                            );
                        }
                    }
                }
            });
        }
        for (is_uv, register) in [
            (true, AppWindow::on_gpu_tuning_auto_uv as fn(&AppWindow, _)),
            (false, AppWindow::on_gpu_tuning_auto_oc as fn(&AppWindow, _)),
        ] {
            let shared_c = shared.clone();
            let weak = window.as_weak();
            register(&window, move || {
                let Some(win) = weak.upgrade() else {
                    return;
                };
                let gpu_id = win.get_selected_gpu().id.to_string();
                let config = if is_uv {
                    AutoTuneConfig::safe_undervolt()
                } else {
                    AutoTuneConfig::safe_overclock()
                };
                win.set_gpu_tuning_error(false);
                if let Ok(state) = shared_c.lock() {
                    win.set_gpu_tuning_status(
                        state.localizer.tr("gpu_tuning_autotune_running").into(),
                    );
                }
                let weak_bg = weak.clone();
                let shared_bg = shared_c.clone();
                thread::spawn(move || {
                    let resp = client::send_request_typed(
                        std::path::Path::new(DEFAULT_SOCKET_PATH),
                        &RpcRequest::StartAutoTune { gpu_id, config },
                    );
                    let _ = slint::invoke_from_event_loop(move || {
                        if let (Ok(state), Some(w)) = (shared_bg.lock(), weak_bg.upgrade()) {
                            match resp {
                                Ok(RpcResponse::AutoTuneResult(report)) => {
                                    if let Some(vo) = report.confirmed_profile.voltage_offset_mv {
                                        w.set_gpu_tuning_voltage_offset_mv(vo);
                                    }
                                    if let Some(co) = report.confirmed_profile.core_clock_offset_mhz
                                    {
                                        w.set_gpu_tuning_core_offset_mhz(co);
                                    }
                                    if let Some(path) = default_profiles_path() {
                                        let mut map = load_profiles(&path);
                                        map.insert(
                                            report.confirmed_profile.gpu_id.clone(),
                                            report.confirmed_profile,
                                        );
                                        let _ = save_profiles(&path, &map);
                                    }
                                    w.set_gpu_tuning_error(report.reverted);
                                    w.set_gpu_tuning_status(report.reason.into());
                                }
                                Ok(RpcResponse::Error { message }) => {
                                    w.set_gpu_tuning_error(true);
                                    w.set_gpu_tuning_status(message.into());
                                }
                                Err(err) => {
                                    w.set_gpu_tuning_error(true);
                                    w.set_gpu_tuning_status(
                                        format_tuning_rpc_error(err, &state.localizer).into(),
                                    );
                                }
                                _ => {}
                            }
                        }
                    });
                });
            });
        }
    }

    {
        let shared_c = shared.clone();
        let weak = window.as_weak();
        window.on_change_theme(move |mode| {
            if let (Ok(mut state), Some(win)) = (shared_c.lock(), weak.upgrade()) {
                state.settings.palette = crate::settings::PalettePreset::VoltixDefault;
                state.settings.theme = match mode {
                    0 => ThemePreference::System,
                    2 => ThemePreference::Light,
                    _ => ThemePreference::Dark,
                };
                persist_settings(&state);
                apply_theme_to_window(&win, state.settings.theme);
                apply_settings_to_window(&win, &state.settings, state.config_path.as_deref());
            }
        });
    }

    {
        let shared_c = shared.clone();
        let weak = window.as_weak();
        window.on_change_language(move |lang_idx| {
            if let (Ok(mut state), Some(win)) = (shared_c.lock(), weak.upgrade()) {
                state.settings.language = match lang_idx {
                    1 => LanguagePreference::English,
                    2 => LanguagePreference::Polish,
                    _ => LanguagePreference::System,
                };
                let resolved = resolve_locale(state.settings.language);
                state.localizer.set_locale(resolved);
                persist_settings(&state);
                apply_i18n_to_window(&win, &state.localizer);
                apply_settings_to_window(&win, &state.settings, state.config_path.as_deref());
                render_snapshot_to_window(&win, &mut state);
            }
        });
    }

    {
        let shared_c = shared.clone();
        let weak = window.as_weak();
        window.on_change_temp_unit(move |unit_idx| {
            if let (Ok(mut state), Some(win)) = (shared_c.lock(), weak.upgrade()) {
                state.settings.temperature_unit = match unit_idx {
                    1 => TemperatureUnit::Fahrenheit,
                    _ => TemperatureUnit::Celsius,
                };
                persist_settings(&state);
                apply_settings_to_window(&win, &state.settings, state.config_path.as_deref());
                render_snapshot_to_window(&win, &mut state);
            }
        });
    }

    {
        let shared_c = shared.clone();
        let condvar_c = condvar.clone();
        let weak = window.as_weak();
        window.on_change_polling_ms(move |ms| {
            if let (Ok(mut state), Some(win)) = (shared_c.lock(), weak.upgrade()) {
                state.settings.polling_interval_ms = ms.max(250) as u64;
                state.settings.validate();
                persist_settings(&state);
                apply_settings_to_window(&win, &state.settings, state.config_path.as_deref());
                condvar_c.notify_all();
            }
        });
    }

    // Asynchronous Disk & RAM benchmark worker controls (Diagnostics Tab)
    {
        use std::sync::atomic::{AtomicBool, Ordering};
        let bench_cancel = Arc::new(AtomicBool::new(false));
        let size_from_idx = |idx: i32| -> u64 {
            match idx {
                0 => 256,
                2 => 1024,
                _ => 512,
            }
        };

        {
            let cancel = bench_cancel.clone();
            let weak = window.as_weak();
            window.on_cancel_benchmark(move || {
                cancel.store(true, Ordering::SeqCst);
                if let Some(win) = weak.upgrade() {
                    win.set_bench_status("Cancelling benchmark…".into());
                }
            });
        }
        {
            let cancel = bench_cancel.clone();
            let weak = window.as_weak();
            window.on_run_disk_benchmark(move |mount_idx, size_idx| {
                let Some(win) = weak.upgrade() else {
                    return;
                };
                if win.get_bench_running() {
                    return;
                }
                let mount_path = win
                    .get_bench_mounts()
                    .row_data(mount_idx.max(0) as usize)
                    .map(|s| PathBuf::from(s.as_str()))
                    .unwrap_or_else(std::env::temp_dir);

                cancel.store(false, Ordering::SeqCst);
                win.set_bench_running(true);
                win.set_bench_progress(1.0);
                win.set_bench_status(
                    format!("Starting disk benchmark on {}…", mount_path.display()).into(),
                );
                update_vec_model(win.get_bench_results(), Vec::new());

                let cancel_bg = cancel.clone();
                let weak_bg = weak.clone();
                let cfg = crate::benchmarks::DiskBenchmarkConfig {
                    mount_point: mount_path,
                    file_size_mib: size_from_idx(size_idx),
                    rand_burst_ms: 2000,
                };
                thread::spawn(move || {
                    let result = crate::benchmarks::run_disk_benchmark(&cfg, &cancel_bg, |prog| {
                        let weak_p = weak_bg.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = weak_p.upgrade() {
                                w.set_bench_progress(prog.percent);
                                w.set_bench_status(prog.phase.into());
                            }
                        });
                    });
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = weak_bg.upgrade() {
                            w.set_bench_running(false);
                            match result {
                                Ok(r) => {
                                    w.set_bench_progress(100.0);
                                    w.set_bench_status(
                                        format!(
                                            "Disk benchmark done ({}, {} MiB, {}).",
                                            r.mount_point,
                                            r.file_size_mib,
                                            if r.used_direct_io {
                                                "O_DIRECT"
                                            } else {
                                                "sync_all"
                                            }
                                        )
                                        .into(),
                                    );
                                    let rows = vec![
                                        ControlRow {
                                            label: "Seq Read (1 MiB)".into(),
                                            value: format!("{:.1} MiB/s", r.seq_read_mibs).into(),
                                            detail: "".into(),
                                        },
                                        ControlRow {
                                            label: "Seq Write (1 MiB)".into(),
                                            value: format!("{:.1} MiB/s", r.seq_write_mibs).into(),
                                            detail: "".into(),
                                        },
                                        ControlRow {
                                            label: "Random 4K Read".into(),
                                            value: format!(
                                                "{:.1} MiB/s · {:.0} IOPS",
                                                r.rand4k_read_mibs, r.rand4k_read_iops
                                            )
                                            .into(),
                                            detail: "".into(),
                                        },
                                        ControlRow {
                                            label: "Random 4K Write".into(),
                                            value: format!(
                                                "{:.1} MiB/s · {:.0} IOPS",
                                                r.rand4k_write_mibs, r.rand4k_write_iops
                                            )
                                            .into(),
                                            detail: "".into(),
                                        },
                                    ];
                                    update_vec_model(w.get_bench_results(), rows);
                                }
                                Err(err) => {
                                    w.set_bench_progress(0.0);
                                    w.set_bench_status(err.to_string().into());
                                }
                            }
                        }
                    });
                });
            });
        }
        {
            let cancel = bench_cancel.clone();
            let shared_c = shared.clone();
            let weak = window.as_weak();
            window.on_run_ram_benchmark(move |size_idx| {
                let Some(win) = weak.upgrade() else {
                    return;
                };
                if win.get_bench_running() {
                    return;
                }
                let avail_ram = shared_c.lock().ok().and_then(|s| {
                    s.latest_snapshot
                        .as_ref()
                        .and_then(|snap| snap.memory.available_bytes.copied())
                });
                cancel.store(false, Ordering::SeqCst);
                win.set_bench_running(true);
                win.set_bench_progress(1.0);
                win.set_bench_status("Starting RAM bandwidth & latency benchmark…".into());
                update_vec_model(win.get_bench_results(), Vec::new());

                let cancel_bg = cancel.clone();
                let weak_bg = weak.clone();
                let cfg = crate::benchmarks::RamBenchmarkConfig {
                    requested_mib: size_from_idx(size_idx),
                    available_ram_bytes: avail_ram,
                    ..Default::default()
                };

                thread::spawn(move || {
                    let result = crate::benchmarks::run_ram_benchmark(&cfg, &cancel_bg, |prog| {
                        let weak_p = weak_bg.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = weak_p.upgrade() {
                                w.set_bench_progress(prog.percent);
                                w.set_bench_status(prog.phase.into());
                            }
                        });
                    });
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = weak_bg.upgrade() {
                            w.set_bench_running(false);
                            match result {
                                Ok(r) => {
                                    w.set_bench_progress(100.0);
                                    w.set_bench_status(
                                        format!(
                                            "RAM benchmark done ({} MiB × {} threads).",
                                            r.buffer_mib, r.threads
                                        )
                                        .into(),
                                    );
                                    let rows = vec![
                                        ControlRow {
                                            label: "RAM Seq Read".into(),
                                            value: format!("{:.2} GB/s", r.read_gbs).into(),
                                            detail: "".into(),
                                        },
                                        ControlRow {
                                            label: "RAM Seq Write".into(),
                                            value: format!("{:.2} GB/s", r.write_gbs).into(),
                                            detail: "".into(),
                                        },
                                        ControlRow {
                                            label: "RAM Copy (STREAM)".into(),
                                            value: format!("{:.2} GB/s", r.copy_gbs).into(),
                                            detail: "".into(),
                                        },
                                        ControlRow {
                                            label: "DRAM Latency (Sattolo)".into(),
                                            value: format!("{:.1} ns", r.latency_ns).into(),
                                            detail: "".into(),
                                        },
                                    ];
                                    update_vec_model(w.get_bench_results(), rows);
                                }
                                Err(err) => {
                                    w.set_bench_progress(0.0);
                                    w.set_bench_status(err.to_string().into());
                                }
                            }
                        }
                    });
                });
            });
        }
    }

    // Spawn background monitoring thread
    let monitor_handle = spawn_monitor_thread(shared.clone(), condvar.clone(), window.as_weak());

    crate::diagnostics::mark("entering UI event loop (not first frame)");
    let run_result = window.run();

    // Signal shutdown and join background monitoring thread cleanly
    if let Ok(mut state) = shared.lock() {
        state.shutdown = true;
        condvar.notify_all();
    }
    if let Ok(handle) = monitor_handle {
        let _ = handle.join();
    }

    run_result
}

fn spawn_monitor_thread(
    shared: Arc<Mutex<SharedState>>,
    condvar: Arc<Condvar>,
    weak_window: slint::Weak<AppWindow>,
) -> std::io::Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("voltix-monitor".to_string())
        .spawn(move || {
            let mut engine = MonitoringEngine::new();
            crate::diagnostics::mark("monitoring engine initialized");

            // Brief non-busy warmup so the initial /proc/stat delta has elapsed ticks
            if let Ok(guard) = shared.lock() {
                if !guard.shutdown {
                    let _ = condvar.wait_timeout(guard, Duration::from_millis(160));
                }
            }

            #[cfg(target_os = "android")]
            let mut paused = false;
            loop {
                let (should_stop, interval) = match shared.lock() {
                    Ok(guard) => (
                        guard.shutdown,
                        Duration::from_millis({
                            #[cfg(target_os = "android")]
                            {
                                if !crate::platform::android_bridge::snapshot().foreground {
                                    guard.settings.polling_interval_ms.max(5000)
                                } else {
                                    guard.settings.polling_interval_ms
                                }
                            }
                            #[cfg(not(target_os = "android"))]
                            {
                                guard.settings.polling_interval_ms
                            }
                        }),
                    ),
                    Err(_) => break,
                };
                if should_stop {
                    break;
                }

                #[cfg(target_os = "android")]
                {
                    if !crate::platform::android_bridge::snapshot().foreground {
                        paused = true;
                        if let Ok(guard) = shared.lock() {
                            if guard.shutdown {
                                break;
                            }
                            let _ = condvar.wait_timeout(guard, Duration::from_secs(1));
                        }
                        continue;
                    }
                    if paused {
                        engine.resume_after_pause();
                        paused = false;
                    }
                }
                if let Ok(mut state) = shared.lock() {
                    engine.want_processes = state.settings.last_page == 10;
                    engine.selected_process = state.selected_process;
                    if state.force_process_refresh {
                        state.force_process_refresh = false;
                        engine.invalidate_processes();
                    }
                }
                let snapshot = engine.collect_snapshot();

                {
                    let Ok(mut state) = shared.lock() else {
                        break;
                    };
                    if state.shutdown {
                        break;
                    }
                    let ts = snapshot.sampled_at;
                    if state.last_cpu_scope != snapshot.cpu.utilization_scope {
                        state.cpu_history = BoundedHistory::new(HISTORY_CAPACITY);
                        state.control_histories[0] = BoundedHistory::new(901);
                        state.control_chart_stamp = None;
                        state.last_cpu_scope = snapshot.cpu.utilization_scope;
                    }
                    let cpu_sample = match snapshot.cpu.utilization_scope {
                        CpuUtilizationScope::SystemWide => {
                            snapshot.cpu.overall_utilization.copied()
                        }
                        CpuUtilizationScope::ProcessOnly => {
                            snapshot.cpu.process_utilization.copied()
                        }
                        CpuUtilizationScope::Unavailable => None,
                    };
                    let gpu_id = snapshot
                        .gpus
                        .get(state.selected_gpu_index)
                        .map(|g| g.id.clone());
                    if state.control_gpu_id != gpu_id {
                        state.control_gpu_id = gpu_id;
                        state.control_histories[1] = BoundedHistory::new(901);
                        state.control_chart_stamp = None;
                    }
                    state.cpu_history.push(ts, cpu_sample);
                    if state.control_histories[0]
                        .samples()
                        .back()
                        .is_none_or(|last| {
                            ts.duration_since(last.timestamp) >= Duration::from_secs(1)
                        })
                    {
                        let samples = crate::control_center::chart_samples(
                            &snapshot,
                            cpu_sample,
                            state.selected_gpu_index,
                        );
                        for (history, value) in state.control_histories.iter_mut().zip(samples) {
                            history.push(ts, value);
                        }
                    }
                    state
                        .ram_history
                        .push(ts, snapshot.memory.utilization_percent.copied());

                    prune_stale_gpu_histories(&mut state.gpu_histories, ts);
                    for gpu in &snapshot.gpus {
                        let entry = state
                            .gpu_histories
                            .entry(gpu.id.clone())
                            .or_insert_with(|| BoundedHistory::new(HISTORY_CAPACITY));
                        entry.push(ts, gpu.utilization_percent.copied());
                    }

                    state.latest_snapshot = Some(snapshot);
                }

                let shared_ui = shared.clone();
                let weak_ui = weak_window.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let (Ok(mut state), Some(win)) = (shared_ui.lock(), weak_ui.upgrade()) {
                        render_snapshot_to_window(&win, &mut state);
                        crate::diagnostics::first_sample();
                    }
                });

                let Ok(guard) = shared.lock() else {
                    break;
                };
                if guard.shutdown {
                    break;
                }
                let _ = condvar.wait_timeout(guard, interval);
            }
        })
}

fn persist_settings(state: &SharedState) {
    if let Some(path) = &state.config_path {
        if let Err(err) = state.settings.save_to(path) {
            log::warn!("Failed to persist settings: {err}");
        }
    }
}

fn apply_theme_to_window(window: &AppWindow, pref: ThemePreference) {
    let is_dark = match pref {
        ThemePreference::Dark => true,
        ThemePreference::Light => false,
        ThemePreference::System => detect_system_dark_mode(),
    };
    window.global::<Theme>().set_dark_mode(is_dark);
}

fn apply_settings_to_window(
    window: &AppWindow,
    settings: &UserSettings,
    config_path: Option<&std::path::Path>,
) {
    #[cfg(target_os = "android")]
    crate::platform::android_bridge::polling(settings.polling_interval_ms);
    window
        .global::<Theme>()
        .set_interface_mode(match settings.interface_mode {
            crate::settings::InterfaceMode::Modern => 0,
            crate::settings::InterfaceMode::Professional => 1,
            crate::settings::InterfaceMode::Gaming => 2,
        });
    window
        .global::<Theme>()
        .set_palette(match settings.palette {
            crate::settings::PalettePreset::VoltixDefault => 0,
            crate::settings::PalettePreset::Cyberpunk => 1,
            crate::settings::PalettePreset::Emerald => 2,
            crate::settings::PalettePreset::Minimal => 3,
            crate::settings::PalettePreset::Custom => 4,
        });
    let custom = &settings.custom_theme;
    let theme = window.global::<Theme>();
    theme.set_custom_background(crate::custom_theme::CustomTheme::color(&custom.background));
    theme.set_custom_surface(crate::custom_theme::CustomTheme::color(&custom.surface));
    theme.set_custom_text(crate::custom_theme::CustomTheme::color(&custom.text));
    theme.set_custom_accent(crate::custom_theme::CustomTheme::color(&custom.accent));
    theme.set_custom_on_accent(custom.accent_foreground());
    theme.set_custom_cpu(crate::custom_theme::CustomTheme::color(&custom.cpu));
    theme.set_custom_gpu(crate::custom_theme::CustomTheme::color(&custom.gpu));
    theme.set_custom_ram(crate::custom_theme::CustomTheme::color(&custom.ram));
    theme.set_custom_vram(crate::custom_theme::CustomTheme::color(&custom.vram));
    theme.set_custom_dark(custom.dark_background());
    window.set_custom_theme_json(SharedString::from(
        serde_json::to_string_pretty(custom).unwrap_or_default(),
    ));
    let names: Vec<SharedString> = settings
        .saved_themes
        .keys()
        .map(|name| SharedString::from(name.as_str()))
        .collect();
    window.set_saved_theme_names(ModelRc::from(Rc::new(VecModel::from(names))));
    window
        .global::<Theme>()
        .set_accent_index(settings.accent as i32);
    window
        .global::<Theme>()
        .set_polish(resolve_locale(settings.language) == crate::localization::LocaleCode::Pl);
    let overlay = &settings.overlay;
    window.set_overlay_enabled(overlay.enabled);
    window.set_overlay_position(overlay.position.index());
    window.set_overlay_font(i32::from(overlay.font_size));
    window.set_overlay_opacity(i32::from(overlay.opacity));
    window.set_overlay_fps(overlay.fps);
    window.set_overlay_frametime(overlay.frametime);
    window.set_overlay_cpu(overlay.cpu);
    window.set_overlay_gpu(overlay.gpu);
    window.set_overlay_temperatures(overlay.temperatures);
    window.set_overlay_memory(overlay.memory);
    window.set_overlay_gpu_power(overlay.gpu_power);
    window.set_overlay_opengl_dlsym(overlay.opengl_dlsym);
    window.set_overlay_command(SharedString::from(overlay.steam_launch_options()));
    window.set_theme_mode(match settings.theme {
        ThemePreference::System => 0,
        ThemePreference::Dark => 1,
        ThemePreference::Light => 2,
    });
    window.set_language_mode(match settings.language {
        LanguagePreference::System => 0,
        LanguagePreference::English => 1,
        LanguagePreference::Polish => 2,
    });
    window.set_temp_unit(match settings.temperature_unit {
        TemperatureUnit::Celsius => 0,
        TemperatureUnit::Fahrenheit => 1,
    });
    window.set_polling_ms(settings.polling_interval_ms as i32);
    window.set_polling_badge_text(SharedString::from(format!(
        "{} ms",
        settings.polling_interval_ms
    )));
    window.set_config_path(SharedString::from(
        config_path
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "-".to_string()),
    ));
}

pub fn apply_i18n_to_window(window: &AppWindow, loc: &Localizer) {
    let was_updating = window.get_cc_updating();
    let caps = crate::platform::PlatformCapabilities::current();
    window.set_cap_can_tune_gpu(caps.can_tune_gpu);
    window.set_cap_can_kill_processes(caps.can_kill_processes);
    window.set_cap_has_per_process_cpu(caps.has_per_process_cpu);
    window.set_cap_has_mangohud(caps.has_mangohud_studio);
    window.set_cap_can_benchmark(caps.has_benchmarks);
    window.set_cc_updating(true);
    crate::control_center::localize(window, loc);
    let i18n = window.global::<I18n>();
    window.set_custom_theme_status(
        loc.diagnostic(window.get_custom_theme_source().as_str())
            .into(),
    );
    i18n.set_locale(loc.locale().as_str().into());
    i18n.set_messages(ModelRc::new(VecModel::from(
        crate::localization::UI_KEYS
            .iter()
            .map(|key| SharedString::from(loc.tr(key)))
            .collect::<Vec<_>>(),
    )));
    window.set_manager_status(
        loc.diagnostic(window.get_manager_status_source().as_str())
            .into(),
    );
    window.set_manager_preview(
        loc.diagnostic(window.get_manager_preview_source().as_str())
            .into(),
    );
    i18n.set_app_name(SharedString::from(loc.tr("app_name")));
    i18n.set_app_version(SharedString::from(env!("CARGO_PKG_VERSION")));
    i18n.set_nav_dashboard(SharedString::from(loc.tr("nav_dashboard")));
    i18n.set_nav_cpu(SharedString::from(loc.tr("nav_cpu")));
    i18n.set_nav_gpu(SharedString::from(loc.tr("nav_gpu")));
    i18n.set_nav_memory(SharedString::from(loc.tr("nav_memory")));
    i18n.set_nav_storage(SharedString::from(loc.tr("nav_storage")));
    i18n.set_nav_system(SharedString::from(loc.tr("nav_system")));
    i18n.set_nav_settings(SharedString::from(loc.tr("nav_settings")));

    i18n.set_nav_short_dashboard(SharedString::from(loc.tr("nav_short_dashboard")));
    i18n.set_nav_short_cpu(SharedString::from(loc.tr("nav_short_cpu")));
    i18n.set_nav_short_gpu(SharedString::from(loc.tr("nav_short_gpu")));
    i18n.set_nav_short_memory(SharedString::from(loc.tr("nav_short_memory")));
    i18n.set_nav_short_storage(SharedString::from(loc.tr("nav_short_storage")));
    i18n.set_nav_short_system(SharedString::from(loc.tr("nav_short_system")));
    i18n.set_nav_short_settings(SharedString::from(loc.tr("nav_short_settings")));

    i18n.set_status_polling(SharedString::from(loc.tr("status_polling")));
    i18n.set_status_unavailable(SharedString::from(loc.tr("status_unavailable")));
    i18n.set_status_unsupported(SharedString::from(loc.tr("status_unsupported")));
    i18n.set_status_permission_denied(SharedString::from(loc.tr("status_permission_denied")));
    i18n.set_status_sampling(SharedString::from(loc.tr("status_sampling")));
    i18n.set_status_no_data(SharedString::from(loc.tr("status_no_data")));

    i18n.set_header_cpu_short(SharedString::from(loc.tr("header_cpu_short")));
    i18n.set_header_app_cpu_short(SharedString::from(loc.tr("header_app_cpu_short")));
    i18n.set_header_subtitle_dashboard(SharedString::from(loc.tr("header_subtitle_dashboard")));
    i18n.set_header_subtitle_cpu(SharedString::from(loc.tr("header_subtitle_cpu")));
    i18n.set_header_subtitle_gpu(SharedString::from(loc.tr("header_subtitle_gpu")));
    i18n.set_header_subtitle_memory(SharedString::from(loc.tr("header_subtitle_memory")));
    i18n.set_header_subtitle_storage(SharedString::from(loc.tr("header_subtitle_storage")));
    i18n.set_header_subtitle_system(SharedString::from(loc.tr("header_subtitle_system")));
    i18n.set_header_subtitle_settings(SharedString::from(loc.tr("header_subtitle_settings")));

    i18n.set_dash_cpu_card(SharedString::from(loc.tr("dash_cpu_card")));
    i18n.set_dash_cpu_app_card(SharedString::from(loc.tr("dash_cpu_app_card")));
    i18n.set_dash_cpu_sys_restricted(SharedString::from(loc.tr("dash_cpu_sys_restricted")));
    i18n.set_dash_gpu_card(SharedString::from(loc.tr("dash_gpu_card")));
    i18n.set_dash_ram_card(SharedString::from(loc.tr("dash_ram_card")));
    i18n.set_dash_vram_card(SharedString::from(loc.tr("dash_vram_card")));
    i18n.set_dash_uptime_card(SharedString::from(loc.tr("dash_uptime_card")));
    i18n.set_dash_cpu_history(SharedString::from(loc.tr("dash_cpu_history")));
    i18n.set_dash_cpu_app_history(SharedString::from(loc.tr("dash_cpu_app_history")));
    i18n.set_dash_ram_history(SharedString::from(loc.tr("dash_ram_history")));
    i18n.set_dash_gpu_history(SharedString::from(loc.tr("dash_gpu_history")));

    i18n.set_cpu_model(SharedString::from(loc.tr("cpu_model")));
    i18n.set_cpu_vendor(SharedString::from(loc.tr("cpu_vendor")));
    i18n.set_cpu_arch(SharedString::from(loc.tr("cpu_arch")));
    i18n.set_cpu_overall_util(SharedString::from(loc.tr("cpu_overall_util")));
    i18n.set_cpu_process_util(SharedString::from(loc.tr("cpu_process_util")));
    i18n.set_cpu_frequency(SharedString::from(loc.tr("cpu_frequency")));
    i18n.set_cpu_temperature(SharedString::from(loc.tr("cpu_temperature")));
    i18n.set_cpu_cores_threads(SharedString::from(loc.tr("cpu_cores_threads")));
    i18n.set_cpu_per_core(SharedString::from(loc.tr("cpu_per_core")));
    i18n.set_cpu_history_title(SharedString::from(loc.tr("cpu_history_title")));
    i18n.set_cpu_app_history_title(SharedString::from(loc.tr("cpu_app_history_title")));

    i18n.set_gpu_selector(SharedString::from(loc.tr("gpu_selector")));
    i18n.set_gpu_none_detected(SharedString::from(loc.tr("gpu_none_detected")));
    i18n.set_gpu_name(SharedString::from(loc.tr("gpu_name")));
    i18n.set_gpu_vendor(SharedString::from(loc.tr("gpu_vendor")));
    i18n.set_gpu_driver(SharedString::from(loc.tr("gpu_driver")));
    i18n.set_gpu_utilization(SharedString::from(loc.tr("gpu_utilization")));
    i18n.set_gpu_vram(SharedString::from(loc.tr("gpu_vram")));
    i18n.set_gpu_temperature(SharedString::from(loc.tr("gpu_temperature")));
    i18n.set_gpu_core_clock(SharedString::from(loc.tr("gpu_core_clock")));
    i18n.set_gpu_mem_clock(SharedString::from(loc.tr("gpu_mem_clock")));
    i18n.set_gpu_power_draw(SharedString::from(loc.tr("gpu_power_draw")));
    i18n.set_gpu_power_limit(SharedString::from(loc.tr("gpu_power_limit")));
    i18n.set_gpu_fan_speed(SharedString::from(loc.tr("gpu_fan_speed")));
    i18n.set_gpu_tuning_title(SharedString::from(loc.tr("gpu_tuning_title")));
    i18n.set_gpu_tuning_apply(SharedString::from(loc.tr("gpu_tuning_apply")));
    i18n.set_gpu_tuning_reset(SharedString::from(loc.tr("gpu_tuning_reset")));
    i18n.set_gpu_tuning_save(SharedString::from(loc.tr("gpu_tuning_save")));
    i18n.set_gpu_tuning_connect(SharedString::from(loc.tr("gpu_tuning_connect")));
    i18n.set_gpu_tuning_auto_uv(SharedString::from(loc.tr("gpu_tuning_auto_uv")));
    i18n.set_gpu_tuning_auto_oc(SharedString::from(loc.tr("gpu_tuning_auto_oc")));
    i18n.set_gpu_tuning_fan_curve(SharedString::from(loc.tr("gpu_tuning_fan_curve")));
    i18n.set_gpu_tuning_core_offset(SharedString::from(loc.tr("gpu_tuning_core_offset")));
    i18n.set_gpu_tuning_mem_offset(SharedString::from(loc.tr("gpu_tuning_mem_offset")));
    i18n.set_gpu_tuning_voltage_offset(SharedString::from(loc.tr("gpu_tuning_voltage_offset")));
    i18n.set_gpu_tuning_vf_max_cap(SharedString::from(loc.tr("gpu_tuning_vf_max_cap")));
    i18n.set_gpu_tuning_vf_auto(SharedString::from(loc.tr("gpu_tuning_vf_auto")));
    i18n.set_gpu_fan_apply(SharedString::from(loc.tr("gpu_fan_apply")));
    i18n.set_gpu_fan_auto(SharedString::from(loc.tr("gpu_fan_auto")));
    i18n.set_gpu_history_title(SharedString::from(loc.tr("gpu_history_title")));
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        window.set_gpu_tuning_error(false);
        window.set_gpu_tuning_status(SharedString::from(loc.tr("gpu_tuning_linux_only")));
    }

    i18n.set_mem_total(SharedString::from(loc.tr("mem_total")));
    i18n.set_mem_used(SharedString::from(loc.tr("mem_used")));
    i18n.set_mem_available(SharedString::from(loc.tr("mem_available")));
    i18n.set_mem_utilization(SharedString::from(loc.tr("mem_utilization")));
    i18n.set_mem_swap_total(SharedString::from(loc.tr("mem_swap_total")));
    i18n.set_mem_swap_used(SharedString::from(loc.tr("mem_swap_used")));
    i18n.set_mem_swap_utilization(SharedString::from(loc.tr("mem_swap_utilization")));
    i18n.set_mem_history_title(SharedString::from(loc.tr("mem_history_title")));

    i18n.set_storage_empty(SharedString::from(loc.tr("storage_empty")));
    i18n.set_storage_device(SharedString::from(loc.tr("storage_device")));
    i18n.set_storage_mount(SharedString::from(loc.tr("storage_mount")));
    i18n.set_storage_fs(SharedString::from(loc.tr("storage_fs")));
    i18n.set_storage_used(SharedString::from(loc.tr("storage_used")));
    i18n.set_storage_available(SharedString::from(loc.tr("storage_available")));
    i18n.set_storage_total(SharedString::from(loc.tr("storage_total")));

    i18n.set_sys_os_section(SharedString::from(loc.tr("sys_os_section")));
    i18n.set_sys_hw_section(SharedString::from(loc.tr("sys_hw_section")));
    i18n.set_sys_os_name(SharedString::from(loc.tr("sys_os_name")));
    i18n.set_sys_kernel(SharedString::from(loc.tr("sys_kernel")));
    i18n.set_sys_arch(SharedString::from(loc.tr("sys_arch")));
    i18n.set_sys_hostname(SharedString::from(loc.tr("sys_hostname")));
    i18n.set_sys_uptime(SharedString::from(loc.tr("sys_uptime")));
    i18n.set_sys_cpu(SharedString::from(loc.tr("sys_cpu")));
    i18n.set_sys_ram(SharedString::from(loc.tr("sys_ram")));
    i18n.set_sys_gpus(SharedString::from(loc.tr("sys_gpus")));

    i18n.set_settings_appearance(SharedString::from(loc.tr("settings_appearance")));
    i18n.set_settings_theme(SharedString::from(loc.tr("settings_theme")));
    i18n.set_settings_theme_system(SharedString::from(loc.tr("settings_theme_system")));
    i18n.set_settings_theme_dark(SharedString::from(loc.tr("settings_theme_dark")));
    i18n.set_settings_theme_light(SharedString::from(loc.tr("settings_theme_light")));
    i18n.set_settings_localization(SharedString::from(loc.tr("settings_localization")));
    i18n.set_settings_language(SharedString::from(loc.tr("settings_language")));
    i18n.set_settings_lang_system(SharedString::from(loc.tr("settings_lang_system")));
    i18n.set_settings_lang_en(SharedString::from(loc.tr("settings_lang_en")));
    i18n.set_settings_lang_pl(SharedString::from(loc.tr("settings_lang_pl")));
    i18n.set_settings_temp_unit(SharedString::from(loc.tr("settings_temp_unit")));
    i18n.set_settings_monitoring(SharedString::from(loc.tr("settings_monitoring")));
    i18n.set_settings_polling_interval(SharedString::from(loc.tr("settings_polling_interval")));
    i18n.set_settings_config_path(SharedString::from(loc.tr("settings_config_path")));
    i18n.set_settings_saved_auto(SharedString::from(loc.tr("settings_saved_auto")));

    i18n.set_chart_now(SharedString::from(loc.tr("chart_now")));
    i18n.set_chart_60s(SharedString::from(loc.tr("chart_60s")));
    i18n.set_chart_30s(SharedString::from(loc.tr("chart_30s")));
    i18n.set_diag_notice_title(SharedString::from(loc.tr("diag_notice_title")));
    window.set_cc_updating(was_updating);
}

fn visible_charts(page: i32, mode: crate::settings::InterfaceMode) -> (bool, bool, bool) {
    use crate::settings::InterfaceMode;
    (
        page == 0 || page == 1,
        page == 3 || (page == 0 && mode == InterfaceMode::Modern),
        page == 0 || page == 2,
    )
}

fn render_snapshot_to_window(window: &AppWindow, state: &mut SharedState) {
    let Some(snap) = state.latest_snapshot.as_ref() else {
        return;
    };

    let loc = &state.localizer;
    let temp_unit = state.settings.temperature_unit;
    let max_gap = Duration::from_millis((state.settings.polling_interval_ms * 3).max(2500));

    // OS & System
    let (os_text, os_status) = format_metric_str(&snap.system.os_name, loc, |s| s.clone());
    window.set_os_name(os_text.clone());
    window.set_os_status(os_status);
    window.set_os_badge_text(if os_status == 0 {
        os_text
    } else if cfg!(target_os = "android") {
        SharedString::from("Android")
    } else {
        SharedString::from("Linux")
    });

    let (kernel_text, kernel_status) =
        format_metric_str(&snap.system.kernel_version, loc, |s| s.clone());
    window.set_kernel_text(kernel_text);
    window.set_kernel_status(kernel_status);

    let (host_text, host_status) = format_metric_str(&snap.system.hostname, loc, |s| s.clone());
    window.set_hostname(host_text);
    window.set_hostname_status(host_status);

    let (uptime_text, uptime_status) = format_metric_str(&snap.system.uptime_seconds, loc, |s| {
        format_uptime_compact(*s)
    });
    window.set_uptime_text(uptime_text);
    window.set_uptime_status(uptime_status);

    // CPU
    let (sys_util_text, sys_util_status) =
        format_metric_str(&snap.cpu.overall_utilization, loc, |v| format!("{v:.1}%"));
    window.set_cpu_sys_util_text(sys_util_text.clone());
    window.set_cpu_sys_util_percent(snap.cpu.overall_utilization.copied().unwrap_or(0.0) as f32);
    window.set_cpu_sys_util_status(sys_util_status);

    let (proc_util_text, proc_util_status) =
        format_metric_str(&snap.cpu.process_utilization, loc, |v| format!("{v:.1}%"));
    window.set_cpu_process_util_text(proc_util_text.clone());
    window
        .set_cpu_process_util_percent(snap.cpu.process_utilization.copied().unwrap_or(0.0) as f32);
    window.set_cpu_process_util_status(proc_util_status);

    let fmt_temp = |c: &f64| format_temperature(*c, temp_unit);
    let (cpu_temp_text, cpu_temp_status) =
        format_metric_str(&snap.cpu.temperature_celsius, loc, fmt_temp);
    window.set_cpu_temp_text(cpu_temp_text.clone());
    window.set_cpu_temp_status(cpu_temp_status);
    window.set_cpu_temp_source(SharedString::from(
        snap.cpu.temperature_source.clone().unwrap_or_default(),
    ));

    match snap.cpu.utilization_scope {
        CpuUtilizationScope::ProcessOnly => {
            window.set_cpu_header_label(SharedString::from(loc.tr("header_app_cpu_short")));
            if cfg!(target_os = "android") {
                window.set_dash_cpu_card_label(SharedString::from(loc.tr("dash_cpu_card")));
            } else {
                window.set_dash_cpu_card_label(SharedString::from(loc.tr("dash_cpu_app_card")));
            }
            window.set_dash_cpu_util_text(proc_util_text);
            window.set_dash_cpu_util_percent(
                snap.cpu.process_utilization.copied().unwrap_or(0.0) as f32
            );
            window.set_dash_cpu_util_status(proc_util_status);
            let secondary = if cpu_temp_status == 0 {
                format!("{} • {}", cpu_temp_text, loc.tr("dash_cpu_sys_restricted"))
            } else {
                loc.tr("dash_cpu_sys_restricted").to_string()
            };
            window.set_dash_cpu_secondary_text(SharedString::from(secondary));
            window.set_dash_cpu_chart_title(SharedString::from(loc.tr("dash_cpu_app_history")));
            window.set_cpu_chart_title(SharedString::from(loc.tr("cpu_app_history_title")));
        }
        CpuUtilizationScope::SystemWide | CpuUtilizationScope::Unavailable => {
            window.set_cpu_header_label(SharedString::from(loc.tr("header_cpu_short")));
            window.set_dash_cpu_card_label(SharedString::from(loc.tr("dash_cpu_card")));
            window.set_dash_cpu_util_text(sys_util_text);
            window.set_dash_cpu_util_percent(
                snap.cpu.overall_utilization.copied().unwrap_or(0.0) as f32
            );
            window.set_dash_cpu_util_status(sys_util_status);
            window.set_dash_cpu_secondary_text(if cpu_temp_status == 0 {
                cpu_temp_text
            } else {
                SharedString::default()
            });
            window.set_dash_cpu_chart_title(SharedString::from(loc.tr("dash_cpu_history")));
            window.set_cpu_chart_title(SharedString::from(loc.tr("cpu_history_title")));
        }
    }

    window.set_cpu_notice_text(SharedString::from(build_cpu_notice(&snap.cpu, loc)));

    let (cpu_model_text, cpu_model_status) =
        format_metric_str(&snap.cpu.model_name, loc, |s| s.clone());
    window.set_cpu_model(cpu_model_text);
    window.set_cpu_model_status(cpu_model_status);

    let (cpu_vendor_text, cpu_vendor_status) =
        format_metric_str(&snap.cpu.vendor, loc, |s| s.clone());
    window.set_cpu_vendor(cpu_vendor_text);
    window.set_cpu_vendor_status(cpu_vendor_status);
    window.set_cpu_arch(SharedString::from(snap.cpu.architecture.as_str()));

    let cores_threads = format!(
        "{} / {}",
        snap.cpu
            .physical_cores
            .copied()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "-".to_string()),
        snap.cpu
            .logical_cpus
            .copied()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "-".to_string()),
    );
    window.set_cpu_cores_threads(SharedString::from(cores_threads));

    let (cpu_freq_text, cpu_freq_status) =
        format_metric_str(&snap.cpu.average_frequency_mhz, loc, |mhz| {
            format_frequency_mhz(*mhz)
        });
    window.set_cpu_freq_text(cpu_freq_text);
    window.set_cpu_freq_status(cpu_freq_status);

    // Per-core pairs for 2-column grid
    let mut core_rows = Vec::with_capacity(snap.cpu.per_core.len().div_ceil(2));
    for pair in snap.cpu.per_core.chunks(2) {
        let left = &pair[0];
        let (l_val, l_st) =
            format_metric_str(&left.utilization_percent, loc, |v| format!("{v:.1}%"));
        let l_freq = left
            .frequency_mhz
            .copied()
            .map(format_frequency_mhz)
            .unwrap_or_default();

        let (has_right, r_lbl, r_val, r_freq, r_pct, r_st) = if pair.len() > 1 {
            let right = &pair[1];
            let (rv, rst) =
                format_metric_str(&right.utilization_percent, loc, |v| format!("{v:.1}%"));
            let rf = right
                .frequency_mhz
                .copied()
                .map(format_frequency_mhz)
                .unwrap_or_default();
            (
                true,
                SharedString::from(format!("CPU {}", right.id)),
                rv,
                SharedString::from(rf),
                right.utilization_percent.copied().unwrap_or(0.0) as f32,
                rst,
            )
        } else {
            (
                false,
                SharedString::default(),
                SharedString::default(),
                SharedString::default(),
                0.0,
                1,
            )
        };

        core_rows.push(CoreRowItem {
            left_label: SharedString::from(format!("CPU {}", left.id)),
            left_value_text: l_val,
            left_freq_text: SharedString::from(l_freq),
            left_percent: left.utilization_percent.copied().unwrap_or(0.0) as f32,
            left_status: l_st,
            has_right,
            right_label: r_lbl,
            right_value_text: r_val,
            right_freq_text: r_freq,
            right_percent: r_pct,
            right_status: r_st,
        });
    }
    update_vec_model(window.get_cpu_core_rows(), core_rows);

    // Memory
    let (ram_util_text, ram_util_status) =
        format_metric_str(&snap.memory.utilization_percent, loc, |v| {
            format!("{v:.1}%")
        });
    window.set_ram_util_text(ram_util_text);
    window.set_ram_util_percent(snap.memory.utilization_percent.copied().unwrap_or(0.0) as f32);
    window.set_ram_util_status(ram_util_status);

    let (mem_total_text, mem_total_status) =
        format_metric_str(&snap.memory.total_bytes, loc, |b| format_bytes_binary(*b));
    let (mem_used_text, mem_used_status) =
        format_metric_str(&snap.memory.used_bytes, loc, |b| format_bytes_binary(*b));
    let (mem_avail_text, mem_avail_status) =
        format_metric_str(&snap.memory.available_bytes, loc, |b| {
            format_bytes_binary(*b)
        });
    window.set_mem_total_text(mem_total_text.clone());
    window.set_mem_total_status(mem_total_status);
    window.set_mem_used_text(mem_used_text.clone());
    window.set_mem_used_status(mem_used_status);
    window.set_mem_available_text(mem_avail_text);
    window.set_mem_available_status(mem_avail_status);
    window.set_ram_detail_text(if mem_used_status == 0 && mem_total_status == 0 {
        SharedString::from(format!("{mem_used_text} / {mem_total_text}"))
    } else {
        SharedString::default()
    });

    let (swap_total_text, swap_total_status) =
        format_metric_str(&snap.memory.swap_total_bytes, loc, |b| {
            format_bytes_binary(*b)
        });
    let (swap_used_text, swap_used_status) =
        format_metric_str(&snap.memory.swap_used_bytes, loc, |b| {
            format_bytes_binary(*b)
        });
    let (swap_util_text, swap_util_status) =
        format_metric_str(&snap.memory.swap_utilization_percent, loc, |v| {
            format!("{v:.1}%")
        });
    window.set_swap_total_text(swap_total_text);
    window.set_swap_total_status(swap_total_status);
    window.set_swap_used_text(swap_used_text);
    window.set_swap_used_status(swap_used_status);
    window.set_swap_util_text(swap_util_text);
    let swap_pct = snap.memory.swap_utilization_percent.copied().unwrap_or(0.0) as f32;
    window.set_swap_util_percent(swap_pct);
    window.set_swap_util_status(swap_util_status);
    window.set_mem_notice_text(SharedString::from(build_mem_notice(&snap.memory, loc)));

    // GPUs
    let gpu_items: Vec<GpuItem> = snap
        .gpus
        .iter()
        .map(|g| gpu_to_ui_item(g, loc, temp_unit))
        .collect();
    let has_gpus = !gpu_items.is_empty();
    let selected_idx = if has_gpus {
        state.selected_gpu_index.min(gpu_items.len() - 1)
    } else {
        0
    };

    let selected_gpu_item = gpu_items
        .get(selected_idx)
        .cloned()
        .unwrap_or_else(|| empty_gpu_item(loc));

    let sys_gpu_keys: Vec<(String, String, String)> = snap
        .gpus
        .iter()
        .map(|g| {
            let (drv, _) = format_metric_str(&g.driver_version, loc, |s| s.clone());
            (g.name.clone(), g.vendor_name.clone(), drv.to_string())
        })
        .collect();

    update_vec_model(window.get_gpus(), gpu_items);
    if state.render_cache.sys_gpus.as_ref() != Some(&sys_gpu_keys) {
        let sys_gpus: Vec<SystemGpuItem> = sys_gpu_keys
            .iter()
            .map(|(name, vendor, driver)| SystemGpuItem {
                name: SharedString::from(name.as_str()),
                vendor: SharedString::from(vendor.as_str()),
                driver: SharedString::from(driver.as_str()),
            })
            .collect();
        update_vec_model(window.get_system_gpus(), sys_gpus);
        state.render_cache.sys_gpus = Some(sys_gpu_keys);
    }
    window.set_has_gpus(has_gpus);
    window.set_selected_gpu_index(selected_idx as i32);
    window.set_selected_gpu(selected_gpu_item.clone());
    if let Some(gpu) = snap.gpus.get(selected_idx) {
        let is_nvidia = gpu.vendor == crate::models::telemetry::GpuVendor::Nvidia;
        window.set_gpu_tuning_is_nvidia(is_nvidia);
        if state.tuning_gpu_id.as_deref() != Some(gpu.id.as_str()) {
            state.tuning_gpu_id = Some(gpu.id.clone());
            if let Some(limit_w) = gpu.power_limit_watts.copied() {
                let min_w = gpu
                    .power_limit_min_watts
                    .copied()
                    .unwrap_or_else(|| (limit_w * 0.5).clamp(25.0, limit_w));
                let max_w = gpu
                    .power_limit_max_watts
                    .copied()
                    .unwrap_or(limit_w)
                    .max(limit_w)
                    .max(min_w + 1.0);
                window.set_gpu_tuning_power_min(min_w as f32);
                window.set_gpu_tuning_power_max(max_w as f32);
                window.set_gpu_tuning_power_w(limit_w.clamp(min_w, max_w) as f32);
            }
            if let Some(clk) = gpu.core_clock_mhz.copied() {
                if clk >= 1200 {
                    let rounded = (((clk as i32) + 7) / 15 * 15).clamp(1500, 3000);
                    window.set_gpu_tuning_vf_max_clock_mhz(rounded);
                }
            }
        }
    }

    if has_gpus {
        window.set_dash_gpu_util_text(selected_gpu_item.util_text.clone());
        window.set_dash_gpu_util_percent(selected_gpu_item.util_percent);
        window.set_dash_gpu_util_status(selected_gpu_item.util_status);
        window.set_dash_gpu_temp_text(SharedString::from(format!(
            "{} • {}",
            selected_gpu_item.name, selected_gpu_item.temp_text
        )));
        window.set_dash_vram_util_text(selected_gpu_item.vram_text.clone());
        window.set_dash_vram_util_percent(selected_gpu_item.vram_percent);
        window.set_dash_vram_util_status(selected_gpu_item.vram_status);
        window.set_dash_vram_detail_text(selected_gpu_item.vram_subtext.clone());
    } else {
        window.set_dash_gpu_util_text(SharedString::from(loc.tr("status_unavailable")));
        window.set_dash_gpu_util_percent(0.0);
        window.set_dash_gpu_util_status(1);
        window.set_dash_gpu_temp_text(SharedString::from(loc.tr("gpu_none_detected")));
        window.set_dash_vram_util_text(SharedString::from(loc.tr("status_unavailable")));
        window.set_dash_vram_util_percent(0.0);
        window.set_dash_vram_util_status(1);
        window.set_dash_vram_detail_text(SharedString::default());
    }

    // Storage
    let disk_items: Vec<StorageItem> = snap
        .storage
        .iter()
        .map(|d| {
            let (used, _) = format_metric_str(&d.used_bytes, loc, |b| format_bytes_binary(*b));
            let (avail, _) =
                format_metric_str(&d.available_bytes, loc, |b| format_bytes_binary(*b));
            let (total, _) = format_metric_str(&d.total_bytes, loc, |b| format_bytes_binary(*b));
            let (pct_text, st) =
                format_metric_str(&d.utilization_percent, loc, |v| format!("{v:.1}%"));
            StorageItem {
                device: SharedString::from(d.device.as_str()),
                mount_point: SharedString::from(d.mount_point.as_str()),
                filesystem: SharedString::from(d.filesystem.as_str()),
                used_text: used,
                available_text: avail,
                total_text: total,
                percent_text: pct_text,
                percent: d.utilization_percent.copied().unwrap_or(0.0) as f32,
                status: st,
            }
        })
        .collect();
    update_vec_model(window.get_disks(), disk_items);
    window.set_gpu_notice_text(SharedString::from(build_gpu_notice(
        snap.gpus.get(selected_idx),
        loc,
    )));
    window.set_storage_notice_text(SharedString::from(build_storage_notice(&snap.storage, loc)));
    let mounts = collect_writable_bench_mounts(&snap.storage);
    let mount_len = mounts.len() as i32;
    update_vec_model(window.get_bench_mounts(), mounts);
    if mount_len > 0
        && (window.get_bench_mount_index() < 0 || window.get_bench_mount_index() >= mount_len)
    {
        window.set_bench_mount_index(0);
    }

    crate::control_center::render(window, snap, loc, selected_idx);
    crate::process_ui::render(window, snap, loc, &mut state.process_cache);
    if [0, 7, 8].contains(&window.get_current_page()) {
        let source = window.get_cc_chart_source().clamp(0, 9) as usize;
        if let Some(last) = state.control_histories[source].samples().back() {
            let stamp = (
                last.timestamp,
                source as i32,
                window.get_cc_chart_range(),
                loc.locale(),
                window.get_temp_unit(),
            );
            if state.control_chart_stamp != Some(stamp) {
                crate::control_center::render_history(
                    window,
                    &state.control_histories[source],
                    snap.sampled_at,
                    state.settings.polling_interval_ms,
                    loc,
                );
                state.control_chart_stamp = Some(stamp);
            }
        }
    }
    // Real-time bounded 60s charts (update Slint paths only when changed)
    let now = snap.sampled_at;

    let (show_cpu, show_ram, show_gpu) =
        visible_charts(window.get_current_page(), state.settings.interface_mode);
    if show_cpu {
        let cpu_paths = state.cpu_history.build_chart_paths(
            now,
            CHART_WINDOW,
            CHART_VIEWBOX_W,
            CHART_VIEWBOX_H,
            0.0,
            100.0,
            max_gap,
        );
        if state.render_cache.cpu_line != cpu_paths.line_commands {
            window.set_cpu_line_commands(SharedString::from(cpu_paths.line_commands.as_str()));
            state.render_cache.cpu_line = cpu_paths.line_commands;
        }
        if state.render_cache.cpu_area != cpu_paths.area_commands {
            window.set_cpu_area_commands(SharedString::from(cpu_paths.area_commands.as_str()));
            state.render_cache.cpu_area = cpu_paths.area_commands;
        }
        if state.render_cache.cpu_has != Some(cpu_paths.has_data) {
            window.set_cpu_has_history(cpu_paths.has_data);
            state.render_cache.cpu_has = Some(cpu_paths.has_data);
        }
    }
    if show_ram {
        let ram_paths = state.ram_history.build_chart_paths(
            now,
            CHART_WINDOW,
            CHART_VIEWBOX_W,
            CHART_VIEWBOX_H,
            0.0,
            100.0,
            max_gap,
        );
        if state.render_cache.ram_line != ram_paths.line_commands {
            window.set_ram_line_commands(SharedString::from(ram_paths.line_commands.as_str()));
            state.render_cache.ram_line = ram_paths.line_commands;
        }
        if state.render_cache.ram_area != ram_paths.area_commands {
            window.set_ram_area_commands(SharedString::from(ram_paths.area_commands.as_str()));
            state.render_cache.ram_area = ram_paths.area_commands;
        }
        if state.render_cache.ram_has != Some(ram_paths.has_data) {
            window.set_ram_has_history(ram_paths.has_data);
            state.render_cache.ram_has = Some(ram_paths.has_data);
        }
    }
    if show_gpu {
        let (gpu_line, gpu_area, gpu_has, gpu_empty) =
            if let Some(gpu) = snap.gpus.get(selected_idx) {
                if let Some(hist) = state.gpu_histories.get(&gpu.id) {
                    let gpu_paths = hist.build_chart_paths(
                        now,
                        CHART_WINDOW,
                        CHART_VIEWBOX_W,
                        CHART_VIEWBOX_H,
                        0.0,
                        100.0,
                        max_gap,
                    );
                    let empty_msg = if gpu_paths.has_data {
                        String::new()
                    } else {
                        match gpu.utilization_percent.status() {
                            MetricStatus::Unsupported => loc.tr("status_unsupported").to_string(),
                            MetricStatus::PermissionError => {
                                loc.tr("status_permission_denied").to_string()
                            }
                            _ => loc.tr("status_unavailable").to_string(),
                        }
                    };
                    (
                        gpu_paths.line_commands,
                        gpu_paths.area_commands,
                        gpu_paths.has_data,
                        empty_msg,
                    )
                } else {
                    (
                        String::new(),
                        String::new(),
                        false,
                        loc.tr("status_sampling").to_string(),
                    )
                }
            } else {
                (
                    String::new(),
                    String::new(),
                    false,
                    loc.tr("gpu_none_detected").to_string(),
                )
            };

        if state.render_cache.gpu_line != gpu_line {
            window.set_gpu_line_commands(SharedString::from(gpu_line.as_str()));
            state.render_cache.gpu_line = gpu_line;
        }
        if state.render_cache.gpu_area != gpu_area {
            window.set_gpu_area_commands(SharedString::from(gpu_area.as_str()));
            state.render_cache.gpu_area = gpu_area;
        }
        if state.render_cache.gpu_has != Some(gpu_has) {
            window.set_gpu_has_history(gpu_has);
            state.render_cache.gpu_has = Some(gpu_has);
        }
        if !gpu_empty.is_empty() && state.render_cache.gpu_empty != gpu_empty {
            window.set_gpu_chart_empty_text(SharedString::from(gpu_empty.as_str()));
            state.render_cache.gpu_empty = gpu_empty;
        }
    }
}

fn gpu_metric_text(text: SharedString, status: i32, android: bool) -> SharedString {
    if android && status != MetricStatus::Available.as_code() {
        "N/A".into()
    } else {
        text
    }
}

fn gpu_to_ui_item(gpu: &GpuTelemetry, loc: &Localizer, temp_unit: TemperatureUnit) -> GpuItem {
    let (driver_text, driver_status) = format_metric_str(&gpu.driver_version, loc, |s| s.clone());
    let (util_text, util_status) =
        format_metric_str(&gpu.utilization_percent, loc, |v| format!("{v:.0}%"));
    let (vram_text, vram_status) =
        format_metric_str(&gpu.vram_utilization_percent, loc, |v| format!("{v:.1}%"));

    let vram_subtext = match (&gpu.vram_used_bytes, &gpu.vram_total_bytes) {
        (MetricValue::Available(u), MetricValue::Available(t)) => {
            format!("{} / {}", format_bytes_binary(*u), format_bytes_binary(*t))
        }
        _ => String::new(),
    };

    let (temp_text, temp_status) = format_metric_str(&gpu.temperature_celsius, loc, |c| {
        format_temperature(*c, temp_unit)
    });
    let (core_clock_text, core_clock_status) =
        format_metric_str(&gpu.core_clock_mhz, loc, |m| format!("{m} MHz"));
    let (mem_clock_text, mem_clock_status) =
        format_metric_str(&gpu.memory_clock_mhz, loc, |m| format!("{m} MHz"));
    let (power_draw_text, power_draw_status) =
        format_metric_str(&gpu.power_draw_watts, loc, |w| format!("{w:.1} W"));
    let (power_limit_text, power_limit_status) =
        format_metric_str(&gpu.power_limit_watts, loc, |w| format!("{w:.0} W"));
    let (fan_text, fan_status) = match (&gpu.fan_speed_percent, &gpu.fan_rpm) {
        (
            crate::models::metrics::MetricValue::Available(p),
            crate::models::metrics::MetricValue::Available(rpm),
        ) => (SharedString::from(format!("{p}% · {rpm} RPM")), 0),
        (crate::models::metrics::MetricValue::Available(p), _) => {
            (SharedString::from(format!("{p}%")), 0)
        }
        (_, crate::models::metrics::MetricValue::Available(rpm)) => {
            (SharedString::from(format!("{rpm} RPM")), 0)
        }
        _ => format_metric_str(&gpu.fan_speed_percent, loc, |p| format!("{p}%")),
    };

    GpuItem {
        id: SharedString::from(gpu.id.as_str()),
        name: SharedString::from(gpu.name.as_str()),
        vendor_name: SharedString::from(gpu.vendor_name.as_str()),
        pci_slot: SharedString::from(gpu.pci_slot.clone().unwrap_or_default()),
        driver_text,
        driver_status,
        util_text: gpu_metric_text(util_text, util_status, cfg!(target_os = "android")),
        util_percent: gpu.utilization_percent.copied().unwrap_or(0.0) as f32,
        util_status,
        vram_text: gpu_metric_text(vram_text, vram_status, cfg!(target_os = "android")),
        vram_subtext: SharedString::from(vram_subtext),
        vram_percent: gpu.vram_utilization_percent.copied().unwrap_or(0.0) as f32,
        vram_status,
        temp_text: gpu_metric_text(temp_text, temp_status, cfg!(target_os = "android")),
        temp_status,
        core_clock_text: gpu_metric_text(
            core_clock_text,
            core_clock_status,
            cfg!(target_os = "android"),
        ),
        core_clock_status,
        mem_clock_text: gpu_metric_text(
            mem_clock_text,
            mem_clock_status,
            cfg!(target_os = "android"),
        ),
        mem_clock_status,
        power_draw_text: gpu_metric_text(
            power_draw_text,
            power_draw_status,
            cfg!(target_os = "android"),
        ),
        power_draw_status,
        power_limit_text: gpu_metric_text(
            power_limit_text,
            power_limit_status,
            cfg!(target_os = "android"),
        ),
        power_limit_status,
        fan_text: gpu_metric_text(fan_text, fan_status, cfg!(target_os = "android")),
        fan_status,
    }
}

fn empty_gpu_item(loc: &Localizer) -> GpuItem {
    let unavail = SharedString::from(loc.tr("status_unavailable"));
    GpuItem {
        id: SharedString::default(),
        name: unavail.clone(),
        vendor_name: unavail.clone(),
        pci_slot: SharedString::default(),
        driver_text: unavail.clone(),
        driver_status: 1,
        util_text: gpu_metric_text(unavail.clone(), 1, cfg!(target_os = "android")),
        util_percent: 0.0,
        util_status: 1,
        vram_text: gpu_metric_text(unavail.clone(), 1, cfg!(target_os = "android")),
        vram_subtext: SharedString::default(),
        vram_percent: 0.0,
        vram_status: 1,
        temp_text: gpu_metric_text(unavail.clone(), 1, cfg!(target_os = "android")),
        temp_status: 1,
        core_clock_text: gpu_metric_text(unavail.clone(), 1, cfg!(target_os = "android")),
        core_clock_status: 1,
        mem_clock_text: gpu_metric_text(unavail.clone(), 1, cfg!(target_os = "android")),
        mem_clock_status: 1,
        power_draw_text: gpu_metric_text(unavail.clone(), 1, cfg!(target_os = "android")),
        power_draw_status: 1,
        power_limit_text: gpu_metric_text(unavail.clone(), 1, cfg!(target_os = "android")),
        power_limit_status: 1,
        fan_text: gpu_metric_text(unavail, 1, cfg!(target_os = "android")),
        fan_status: 1,
    }
}

fn format_metric_str<T, F>(metric: &MetricValue<T>, loc: &Localizer, fmt: F) -> (SharedString, i32)
where
    F: FnOnce(&T) -> String,
{
    match metric {
        MetricValue::Available(v) => {
            let text = SharedString::from(fmt(v));
            (text, MetricStatus::Available.as_code())
        }
        MetricValue::Unavailable(_) => (
            SharedString::from(loc.tr("status_unavailable")),
            MetricStatus::Unavailable.as_code(),
        ),
        MetricValue::Unsupported(_) => (
            SharedString::from(loc.tr("status_unsupported")),
            MetricStatus::Unsupported.as_code(),
        ),
        MetricValue::PermissionError(_) => (
            SharedString::from(loc.tr("status_permission_denied")),
            MetricStatus::PermissionError.as_code(),
        ),
    }
}

fn build_cpu_notice(cpu: &CpuTelemetry, loc: &Localizer) -> String {
    let mut notes = Vec::new();
    if cpu.overall_utilization.status() == MetricStatus::PermissionError {
        notes.push(loc.tr("diag_cpu_sys_restricted"));
    }
    match cpu.average_frequency_mhz.status() {
        MetricStatus::PermissionError => notes.push(loc.tr("diag_cpu_freq_restricted")),
        MetricStatus::Unsupported => notes.push(loc.tr("diag_cpu_freq_na")),
        MetricStatus::Available | MetricStatus::Unavailable => {}
    }
    match cpu.temperature_celsius.status() {
        MetricStatus::PermissionError => notes.push(loc.tr("diag_cpu_temp_restricted")),
        MetricStatus::Unsupported | MetricStatus::Unavailable => {
            notes.push(loc.tr("diag_cpu_temp_na"))
        }
        MetricStatus::Available => {}
    }
    notes.join("\n")
}

fn build_gpu_notice(gpu: Option<&GpuTelemetry>, loc: &Localizer) -> String {
    let Some(gpu) = gpu else {
        return String::new();
    };
    if cfg!(target_os = "android") {
        return loc.tr("android_gpu_na_note").into();
    }
    let mut notes = Vec::new();
    if gpu.utilization_percent.status() == MetricStatus::PermissionError
        || gpu.core_clock_mhz.status() == MetricStatus::PermissionError
        || gpu.temperature_celsius.status() == MetricStatus::PermissionError
    {
        notes.push(loc.tr("diag_gpu_util_restricted"));
    }
    if gpu.vram_utilization_percent.status() == MetricStatus::Unsupported {
        notes.push(loc.tr("diag_gpu_vram_uma"));
    }
    if gpu.power_draw_watts.status() == MetricStatus::Unsupported
        || gpu.power_limit_watts.status() == MetricStatus::Unsupported
        || gpu.memory_clock_mhz.status() == MetricStatus::Unsupported
        || gpu.fan_speed_percent.status() == MetricStatus::Unsupported
    {
        notes.push(loc.tr("diag_gpu_sensors_na"));
    }
    notes.join("\n")
}

fn build_mem_notice(mem: &MemoryTelemetry, loc: &Localizer) -> String {
    let mut notes = Vec::new();
    if mem.total_bytes.status() == MetricStatus::PermissionError
        || mem.available_bytes.status() == MetricStatus::PermissionError
        || mem.used_bytes.status() == MetricStatus::PermissionError
    {
        notes.push(loc.tr("diag_mem_restricted"));
    }
    if mem.swap_utilization_percent.status() == MetricStatus::Unsupported {
        notes.push(loc.tr("diag_mem_swap_na"));
    }
    notes.join("\n")
}

fn build_storage_notice(storage: &[StorageDeviceTelemetry], loc: &Localizer) -> String {
    let has_perm = storage
        .iter()
        .any(|d| d.utilization_percent.status() == MetricStatus::PermissionError);
    if cfg!(target_os = "android") || has_perm {
        loc.tr("diag_storage_note").to_string()
    } else {
        String::new()
    }
}

#[cfg(target_os = "linux")]
fn update_mangohud_manager(window: &AppWindow, state: &crate::mangohud::Manager) {
    let values = crate::mangohud::parse(&state.profile.config).unwrap_or_default();
    window.set_manager_config(state.profile.config.clone().into());
    window.set_manager_review_before(state.review_before.clone().into());
    window.set_manager_review_after(state.review_after.clone().into());
    let detection = if crate::overlay::mangohud_available() {
        "MangoHud launcher detected; layer/library compatibility is checked by the game."
    } else {
        "MangoHud launcher missing. Install MangoHud before launching a game."
    };
    let status = format!(
        "{detection}\n{}\n{}",
        crate::mangohud::components(),
        state.status
    );
    let loc = Localizer::new(crate::localization::LocaleCode::from_locale_tag(
        window.global::<I18n>().get_locale().as_str(),
    ));
    window.set_manager_status_source(status.clone().into());
    window.set_overlay_copy_status(
        loc.diagnostic(window.get_overlay_copy_source().as_str())
            .into(),
    );
    window.set_manager_status(loc.diagnostic(&status).into());
    let preview = state.preview();
    window.set_manager_preview_source(preview.clone().into());
    window.set_manager_preview(loc.diagnostic(&preview).into());
    let size = values
        .get("font_size")
        .and_then(|v| v.parse::<f32>().ok())
        .unwrap_or(24.0);
    let scale = values
        .get("font_scale")
        .and_then(|v| v.parse::<f32>().ok())
        .unwrap_or(1.0);
    window.set_manager_preview_size((size * scale * 0.6).clamp(8.0, 36.0));
    window.set_manager_target(state.target.display().to_string().into());
    window.set_manager_game(state.profile.game.clone().into());
    window.set_manager_profiles(ModelRc::new(VecModel::from(
        state
            .names()
            .into_iter()
            .map(SharedString::from)
            .collect::<Vec<_>>(),
    )));
    window.set_manager_flags(ModelRc::new(VecModel::from(
        crate::mangohud::METRICS
            .iter()
            .map(|key| values.get(*key).is_some_and(|v| v == "1"))
            .collect::<Vec<_>>(),
    )));
    window.set_manager_values(ModelRc::new(VecModel::from(
        crate::mangohud::APPEARANCE
            .iter()
            .map(|key| SharedString::from(values.get(*key).map_or("", String::as_str)))
            .collect::<Vec<_>>(),
    )));
    let color = |key: &str, fallback: u32| {
        let rgb = values
            .get(key)
            .and_then(|s| u32::from_str_radix(s, 16).ok())
            .unwrap_or(fallback);
        let alpha = values
            .get(if key == "text_color" {
                "alpha"
            } else {
                "background_alpha"
            })
            .and_then(|s| s.parse::<f32>().ok())
            .unwrap_or(1.0);
        slint::Color::from_argb_u8(
            (alpha * 255.0) as u8,
            (rgb >> 16) as u8,
            (rgb >> 8) as u8,
            rgb as u8,
        )
    };
    window.set_manager_color(color("text_color", 0xffffff));
    window.set_manager_background(color("background_color", 0x020202));
}

#[cfg(test)]
mod model_update_tests {
    use super::*;
    #[test]
    fn android_gpu_na_keeps_values_statuses_and_desktop_labels() {
        for status in [
            MetricStatus::Unavailable,
            MetricStatus::Unsupported,
            MetricStatus::PermissionError,
        ] {
            assert_eq!(
                gpu_metric_text("Restricted".into(), status.as_code(), true).as_str(),
                "N/A"
            );
            assert_eq!(
                gpu_metric_text("Restricted".into(), status.as_code(), false).as_str(),
                "Restricted"
            );
        }
        assert_eq!(
            gpu_metric_text("0%".into(), MetricStatus::Available.as_code(), true).as_str(),
            "0%"
        );
        assert_eq!(
            gpu_metric_text("847 MHz".into(), MetricStatus::Available.as_code(), true).as_str(),
            "847 MHz"
        );
    }

    #[test]
    fn stale_gpu_histories_are_pruned_without_losing_recent_samples() {
        let earlier = std::time::Instant::now();
        let now = earlier + Duration::from_secs(66);
        let mut recent = BoundedHistory::new(4);
        recent.push(now - Duration::from_secs(60), Some(42.0));
        let mut stale = BoundedHistory::new(4);
        stale.push(earlier, Some(20.0));
        let mut histories = HashMap::from([
            ("recent".to_string(), recent),
            ("stale".to_string(), stale),
            ("empty".to_string(), BoundedHistory::new(4)),
        ]);
        prune_stale_gpu_histories(&mut histories, now);
        assert_eq!(histories.len(), 1);
        assert_eq!(
            histories["recent"].samples().back().unwrap().value,
            Some(42.0)
        );
    }

    #[test]
    fn chart_visibility_tracks_page_and_mode() {
        use crate::settings::InterfaceMode::{Gaming, Modern, Professional};
        assert_eq!(visible_charts(0, Modern), (true, true, true));
        assert_eq!(visible_charts(0, Gaming), (true, false, true));
        assert_eq!(visible_charts(0, Professional), (true, false, true));
        assert_eq!(visible_charts(1, Modern), (true, false, false));
        assert_eq!(visible_charts(2, Modern), (false, false, true));
        assert_eq!(visible_charts(3, Modern), (false, true, false));
        assert_eq!(visible_charts(6, Modern), (false, false, false));
    }

    #[test]
    fn updates_rows_and_handles_growth_and_shrinkage() {
        let rows = Rc::new(VecModel::from(vec![1, 2, 3]));
        let model = ModelRc::from(rows.clone());
        update_vec_model(model.clone(), vec![1, 4, 3, 5]);
        assert_eq!(rows.row_count(), 4);
        assert_eq!(rows.row_data(1), Some(4));
        assert_eq!(rows.row_data(3), Some(5));
        update_vec_model(model.clone(), vec![7]);
        assert_eq!(rows.row_count(), 1);
        assert_eq!(rows.row_data(0), Some(7));
        update_vec_model(model, Vec::new());
        assert_eq!(rows.row_count(), 0);
    }
}
