//! Basalt UI desktop application shell.
//!
//! Features an Argus-inspired live hardware telemetry strip with GPU-rendered sparklines,
//! a direct custom-argument Basalt launcher backed by a Windows Job Object supervisor,
//! live engine logs, portable `profile/` + `data/` persistence, a configurable local
//! OpenAI-compatible gateway (bind host/port), and named API-key access control.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use basalt_core::presets::PresetStore;
use basalt_core::{DownloadSourcePref, Settings};
use basalt_engines::app_updater::AppUpdateCheckResult;
use basalt_engines::basalt::LocalModel;
use basalt_engines::contract::EngineBuild;
use basalt_engines::python_env::PythonEnvReport;
use basalt_engines::supervisor::{EngineStatus, Supervisor};
use basalt_engines::toolchain::ToolchainReport;
use basalt_engines::updater::{InstalledBasalt, UpdateCheckResult};
use basalt_gateway::{GatewayHandle, GatewayKeyEntry, UpstreamTarget, start_gateway_on_with_host};
use basalt_platform::hardware::{HardwareSnapshot, TelemetryHistory};
use basalt_platform::single_instance::{SingleInstance, acquire};
use basalt_platform::tray::{
    TrayAction, TrayHandle, TrayLabels, apply_app_icon_to_main_windows, set_main_windows_visible,
    spawn_tray,
};
mod api_models;
mod app_log;
mod chat;
mod config_editor;
mod config_studio;
mod hub;
mod lifecycle;
mod models_workspace;
mod monitor;
mod shell;
mod taskbar_progress;
use api_models::ConfigAliasChange;
use basalt_ui::text_input::TextInput;
use basalt_ui::theme;
use chat::ChatPane;
use config_editor::ConfigEditorPane;
use config_studio::{ConfigStudio, PresetBindingRequest};
use gpui::{
    App, AppContext, Bounds, Entity, ScrollHandle, TitlebarOptions, WindowBounds, WindowOptions,
};
use hub::HubPane;
use lifecycle::ApiRuntime;
use models_workspace::{ConfigFactsCache, ModelsFilter, ModelsSort};
use monitor::MonitorState;
use parking_lot::Mutex;
use shell::doctor_preflight::{
    DoctorPreflightResult, DoctorPreflightState, DoctorRequestKey, PendingEngineLaunch,
};
use taskbar_progress::TaskbarProgressSync;

rust_i18n::i18n!("locales", fallback = "en");

/// Interval between automatic self-update checks (24 hours).
const APP_AUTO_CHECK_INTERVAL_MS: u64 = 24 * 60 * 60 * 1000;

/// Full application version embedded at build time (official `x.y.z` or dev `x.y.z-dev.n`).
const APP_VERSION: &str = env!("BASALT_UI_VERSION");

/// Top-level navigation pages in the sidebar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Page {
    /// Argus-style live monitor + custom-args Basalt launcher.
    #[default]
    Workbench,
    /// Local `.basalt` model inventory under `data/models/`.
    Models,
    /// Model-scoped Basalt config file studio.
    Config,
    /// Built-in quick chat test view (M3).
    Chat,
    /// Full monospace engine stdout/stderr stream.
    Logs,
    /// Appearance, language, and gateway settings.
    Settings,
}

impl Page {
    const ALL: [Self; 6] = [
        Self::Workbench,
        Self::Models,
        Self::Config,
        Self::Chat,
        Self::Logs,
        Self::Settings,
    ];

    fn id(self) -> &'static str {
        match self {
            Self::Workbench => "nav-workbench",
            Self::Models => "nav-models",
            Self::Config => "nav-config",
            Self::Chat => "nav-chat",
            Self::Logs => "nav-logs",
            Self::Settings => "nav-settings",
        }
    }

    fn label(self) -> String {
        match self {
            Self::Workbench => rust_i18n::t!("nav.workbench").into_owned(),
            Self::Models => rust_i18n::t!("nav.models").into_owned(),
            Self::Config => rust_i18n::t!("nav.config").into_owned(),
            Self::Chat => rust_i18n::t!("nav.chat").into_owned(),
            Self::Logs => rust_i18n::t!("nav.logs").into_owned(),
            Self::Settings => rust_i18n::t!("nav.settings").into_owned(),
        }
    }
}

/// Sub-tabs inside the Models page: the local library vs. the online download hub.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ModelsSubTab {
    /// Local `.basalt` / `.gguf` inventory and persistent library.
    #[default]
    Local,
    /// Online mirror search + resumable, verified downloads.
    Hub,
}

/// Inline naming state for the Workbench launch preset bar (Unsloth-style).
#[derive(Clone, Debug, PartialEq, Eq)]
enum PresetNaming {
    /// Creating a new preset from the current extra launch arguments.
    New,
    /// Renaming an existing preset in the active model group.
    Rename { target: String },
}

/// Which model row the shared API alias inline editor is currently editing.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ApiAliasEditTarget {
    /// The currently selected model on the Workbench.
    Workbench { hash: String },
    /// A model row in the Settings API models panel.
    Model { hash: String },
}

/// Inline row action for a Models workspace list row.
#[derive(Clone, Copy, Debug)]
enum WorkspaceAction {
    /// Select the model and start the engine.
    Start,
    /// Stop the running engine.
    Stop,
}

#[derive(Clone, Default)]
struct LiveTelemetry {
    hardware: HardwareSnapshot,
    history: TelemetryHistory,
    discovered_exe: Option<EngineBuild>,
    models: Vec<LocalModel>,
    generation: u64,
}

/// Root GPUI view for the Basalt UI desktop window.
#[expect(
    clippy::struct_excessive_bools,
    reason = "tracks independent UI popover, edit, probe, and confirmation toggles"
)]
pub struct BasaltShell {
    page: Page,
    settings: Settings,
    settings_path: Option<PathBuf>,
    presets: PresetStore,
    presets_path: Option<PathBuf>,
    active_preset_name: Option<String>,
    active_config_path: Option<PathBuf>,
    preset_editing: bool,
    preset_menu_open: bool,
    preset_naming: Option<PresetNaming>,
    preset_name_input: Entity<TextInput>,
    confirm_delete_preset: Option<String>,
    pending_config_file: Arc<Mutex<Option<PathBuf>>>,
    config_editor: Entity<ConfigEditorPane>,
    config_editor_alias_events: Arc<Mutex<Vec<ConfigAliasChange>>>,
    config_studio: Entity<ConfigStudio>,
    preset_binding_requests: Arc<Mutex<Vec<PresetBindingRequest>>>,
    api_runtime: ApiRuntime,
    api_alias_input: Entity<TextInput>,
    api_alias_edit: Option<ApiAliasEditTarget>,
    api_help_open: bool,
    api_notice: Option<String>,
    last_api_generation: u64,
    supervisor: Supervisor,
    handoff_exit: Arc<AtomicBool>,
    close_to_tray_flag: Arc<AtomicBool>,
    force_quit_flag: Arc<AtomicBool>,
    tray_actions: Arc<Mutex<Vec<TrayAction>>>,
    _tray_handle: Option<TrayHandle>,
    gateway: Option<GatewayHandle>,
    telemetry: Arc<Mutex<LiveTelemetry>>,
    engine_active_flag: Arc<AtomicBool>,
    exe_input: Entity<TextInput>,
    args_input: Entity<TextInput>,
    models_dir_input: Entity<TextInput>,
    models_download_dir_input: Entity<TextInput>,
    gateway_host_input: Entity<TextInput>,
    gateway_port_input: Entity<TextInput>,
    api_key_name_input: Entity<TextInput>,
    uv_path_input: Entity<TextInput>,
    github_mirror_input: Entity<TextInput>,
    gh_token_input: Entity<TextInput>,
    hf_token_input: Entity<TextInput>,
    gh_auth_busy: bool,
    hf_auth_busy: bool,
    gh_auth_notice: Option<String>,
    hf_auth_notice: Option<String>,
    pending_gh_auth: Arc<Mutex<Option<Result<String, String>>>>,
    pending_hf_auth: Arc<Mutex<Option<Result<String, String>>>>,
    toolchain_report: Option<ToolchainReport>,
    toolchain_probing: bool,
    pending_toolchain: Arc<Mutex<Option<ToolchainReport>>>,
    hfd_installing: bool,
    pending_hfd_install: Arc<Mutex<Option<Result<PathBuf, String>>>>,
    pending_exe_folder: Arc<Mutex<Option<PathBuf>>>,
    pending_models_folder: Arc<Mutex<Option<PathBuf>>>,
    pending_download_dir_folder: Arc<Mutex<Option<PathBuf>>>,
    pending_import_model: Arc<Mutex<Option<PathBuf>>>,
    pending_uv_exe: Arc<Mutex<Option<PathBuf>>>,
    pending_log_export_notice: Arc<Mutex<Option<String>>>,
    pending_monitor_export_notice: Arc<Mutex<Option<String>>>,
    monitor: MonitorState,
    local_ipv4s: Vec<Ipv4Addr>,
    gateway_models: Vec<String>,
    pending_gateway_models: Arc<Mutex<Option<Vec<String>>>>,
    last_gateway_req_count: u64,
    last_in_flight_count: usize,
    taskbar_progress: TaskbarProgressSync,
    anim_phase: u64,
    python_env_report: Option<PythonEnvReport>,
    python_env_probing: bool,
    python_env_probed_for: Option<String>,
    python_env_auto_prepare: bool,
    pending_python_env_report: Arc<Mutex<Option<PythonEnvReport>>>,
    python_install_running: bool,
    pending_python_install_result: Arc<Mutex<Option<Result<(), String>>>>,
    uv_download_confirm_open: bool,
    update_checking: bool,
    update_installing: bool,
    update_stage: Option<String>,
    update_check: Option<Result<UpdateCheckResult, String>>,
    update_notice: Option<String>,
    pending_update_check: Arc<Mutex<Option<Result<UpdateCheckResult, String>>>>,
    pending_update_stage: Arc<Mutex<Option<String>>>,
    pending_update_install: Arc<Mutex<Option<Result<InstalledBasalt, String>>>>,
    app_update_checking: bool,
    app_update_check_automatic: bool,
    app_update_installing: bool,
    app_update_stage: Option<String>,
    app_update_check: Option<Result<AppUpdateCheckResult, String>>,
    app_update_notice: Option<String>,
    pending_app_update_check: Arc<Mutex<Option<Result<AppUpdateCheckResult, String>>>>,
    pending_app_update_stage: Arc<Mutex<Option<String>>>,
    pending_app_update_ready: Arc<Mutex<Option<Result<PathBuf, String>>>>,
    last_app_update_auto_attempt_ms: u64,
    selected_model: Option<PathBuf>,
    selected_model_group: Option<String>,
    model_cascader_open: bool,
    model_cascader_pos: Option<gpui::Point<gpui::Pixels>>,
    model_cascader_hovered_group: Option<String>,
    chat_pane: Entity<ChatPane>,
    models_sub_tab: ModelsSubTab,
    models_search_input: Entity<TextInput>,
    models_search_query: String,
    models_filter: ModelsFilter,
    models_sort: ModelsSort,
    models_workspace_selected: Option<PathBuf>,
    models_cmd_open: bool,
    models_source_open: bool,
    config_facts_cache: Mutex<ConfigFactsCache>,
    hub_pane: Entity<HubPane>,
    completed_downloads: Arc<Mutex<Vec<PathBuf>>>,
    hub_target_dir: Arc<Mutex<PathBuf>>,
    hub_download_dir_configured: Arc<AtomicBool>,
    hub_open_settings_requested: Arc<AtomicBool>,
    hub_download_sources: Arc<Mutex<Vec<DownloadSourcePref>>>,
    hub_toolchain_report: Arc<Mutex<Option<ToolchainReport>>>,
    last_telemetry_gen: u64,
    last_status: EngineStatus,
    last_log_count: usize,
    main_scroll_handle: ScrollHandle,
    notice: Option<String>,
    logs_notice: Option<String>,
    settings_notice: Option<String>,
    doctor_checking: bool,
    doctor_state: Option<DoctorPreflightState>,
    doctor_target: Option<DoctorRequestKey>,
    pending_doctor_result: Arc<Mutex<Option<DoctorPreflightResult>>>,
    doctor_generation: u64,
    pending_engine_launch: Option<PendingEngineLaunch>,
}

pub(crate) use shell::helpers::{
    DragDownloadSource, DragSourcePreview, api_state_label, apply_visual_settings,
    auto_launch_args, compose_launch_args, compose_plan_a_launch_args, current_unix_ms,
    default_launch_preview_plan_a, download_source_meta, format_model_summary, format_short_dir,
    format_unix_ms_utc, group_models_by_dir, merge_preset_args, resolve_app_update_target,
    setting_row, spawn_telemetry_sampler, workspace_stat_card,
};

#[cfg(test)]
mod tests;

/// Starts the Basalt UI desktop application, enforcing one instance per login session.
#[expect(
    clippy::too_many_lines,
    reason = "initializes portable config, engine adoption, gateway retry loop, and GPUI window"
)]
pub fn run() -> ExitCode {
    app_log::init();

    // Single instance: a second launch signals the running instance to show its window and exits
    // before touching settings, engines, the gateway, the tray, or the GPUI window. The binding
    // keeps the mutex guard alive until this function returns, i.e. until process exit.
    let instance = acquire();
    if let SingleInstance::AlreadyRunning = instance {
        log::info!("another instance is already running; activated existing window");
        return ExitCode::SUCCESS;
    }

    let settings_path = basalt_platform::paths::settings_file().ok();
    let settings = settings_path
        .as_deref()
        .and_then(|path| match Settings::load_from_path(path) {
            Ok(loaded) => Some(loaded),
            Err(err) => {
                log::warn!("failed to load settings from {}: {err}", path.display());
                None
            }
        })
        .unwrap_or_default();

    let presets_path = basalt_platform::paths::presets_file().ok();
    let presets = presets_path
        .as_deref()
        .and_then(|path| match PresetStore::load_from_path(path) {
            Ok(loaded) => Some(loaded),
            Err(err) => {
                log::warn!("failed to load presets from {}: {err}", path.display());
                None
            }
        })
        .unwrap_or_default();

    let logs_dir = basalt_platform::paths::logs_dir().unwrap_or_else(|_| PathBuf::from("logs"));
    let runtime_file =
        basalt_platform::paths::runtime_file().unwrap_or_else(|_| logs_dir.join("runtime.json"));
    let supervisor = Supervisor::with_runtime_file(&logs_dir, runtime_file);
    let adopted = supervisor.adopt_if_running();
    if adopted {
        log::info!("adopted already-running Basalt engine without interrupting it");
    }

    let startup_paths: Vec<PathBuf> = settings.library_models.iter().map(PathBuf::from).collect();
    let api_runtime = lifecycle::ApiRuntime::new(
        supervisor.clone(),
        settings.basalt_exe_path.clone(),
        settings.gateway_port,
        presets.clone(),
    );
    api_runtime.enqueue_startup_sync(startup_paths);
    let gateway_host: Arc<dyn basalt_gateway::ModelHost> = Arc::new(api_runtime.clone());

    // Retry briefly when binding the gateway so a seamless restart hands off the port cleanly.
    let mut gateway = None;
    for attempt in 0..15 {
        match start_gateway_on_with_host(
            &settings.gateway_host,
            settings.gateway_port,
            settings.enabled_api_keys(),
            Some(Arc::clone(&gateway_host)),
        ) {
            Ok(handle) => {
                log::info!(
                    "OpenAI Chat gateway listening on {}:{}",
                    handle.host(),
                    handle.port()
                );
                if let EngineStatus::Ready { model_name, port } = supervisor.status() {
                    handle.set_upstream(Some(UpstreamTarget { port, model_name }));
                }
                let named_keys: Vec<GatewayKeyEntry> = if settings.gateway_require_api_key {
                    settings
                        .gateway_api_keys
                        .iter()
                        .filter(|k| k.enabled && !k.key.is_empty())
                        .map(|k| GatewayKeyEntry {
                            name: k.name.clone(),
                            key: k.key.clone(),
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                handle.set_named_api_keys(named_keys);
                if let Ok(data_dir) = basalt_platform::paths::data_dir() {
                    handle.set_telemetry_log_path(
                        data_dir.join("logs").join("gateway-requests.jsonl"),
                    );
                }
                gateway = Some(handle);
                break;
            }
            Err(err) if attempt < 14 => {
                log::debug!("gateway bind retry {attempt}: {err}");
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(err) => {
                log::warn!(
                    "failed to bind gateway on {}:{}: {err}",
                    settings.gateway_host,
                    settings.gateway_port
                );
            }
        }
    }

    let handoff_exit = Arc::new(AtomicBool::new(false));
    let close_to_tray_flag = Arc::new(AtomicBool::new(settings.minimize_to_tray_on_close));
    let force_quit_flag = Arc::new(AtomicBool::new(false));
    let tray_actions: Arc<Mutex<Vec<TrayAction>>> = Arc::new(Mutex::new(Vec::new()));

    // Apply locale before spawning tray so menu labels match the user's configured language.
    apply_visual_settings(&settings);
    let tray_queue = Arc::clone(&tray_actions);
    let tray_handle = spawn_tray(
        TrayLabels {
            tooltip: rust_i18n::t!("app.name").into_owned(),
            open_window: rust_i18n::t!("tray.open_window").into_owned(),
            stop_engine: rust_i18n::t!("tray.stop_engine").into_owned(),
            quit: rust_i18n::t!("tray.quit").into_owned(),
        },
        move |action| {
            tray_queue.lock().push(action);
        },
    );

    let quit_handoff = Arc::clone(&handoff_exit);
    gpui_platform::application().run(move |cx: &mut App| {
        let quit_supervisor = supervisor.clone();
        cx.on_app_quit(move |_cx| {
            if !quit_handoff.load(Ordering::Relaxed) {
                quit_supervisor.stop();
            }
            // Restore the plain taskbar indicator in case inference was still active at exit.
            let _ = basalt_platform::taskbar::set_taskbar_progress(false);
            async {}
        })
        .detach();

        let bounds = Bounds::centered(
            None,
            gpui::size(theme::window_default_w(), theme::window_default_h()),
            cx,
        );
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some(rust_i18n::t!("app.name").into_owned().into()),
                ..TitlebarOptions::default()
            }),
            ..WindowOptions::default()
        };

        let close_flag = Arc::clone(&close_to_tray_flag);
        let quit_flag = Arc::clone(&force_quit_flag);
        let shell_runtime = api_runtime.clone();
        if let Err(err) = cx.open_window(options, move |window, cx| {
            window.on_window_should_close(cx, move |_window, _cx| {
                if close_flag.load(Ordering::Relaxed) && !quit_flag.load(Ordering::Relaxed) {
                    set_main_windows_visible(false);
                    false
                } else {
                    true
                }
            });
            cx.new(|cx| {
                BasaltShell::new(
                    settings,
                    settings_path,
                    presets,
                    presets_path,
                    supervisor,
                    handoff_exit,
                    close_to_tray_flag,
                    force_quit_flag,
                    tray_actions,
                    tray_handle,
                    gateway,
                    shell_runtime,
                    cx,
                )
            })
        }) {
            log::error!("failed to open main window: {err}");
            cx.quit();
        } else {
            apply_app_icon_to_main_windows();
        }
    });

    ExitCode::SUCCESS
}
