//! Basalt UI desktop application shell.
//!
//! Features an Argus-inspired live hardware telemetry strip with GPU-rendered sparklines,
//! a direct custom-argument Basalt launcher backed by a Windows Job Object supervisor,
//! live engine logs, portable `profile/` + `data/` persistence, a configurable local
//! OpenAI-compatible gateway (bind host/port), and named API-key access control.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use basalt_core::presets::PresetStore;
use basalt_core::{
    ApiKeyEntry, DownloadSourceKind, DownloadSourcePref, GithubMirror, Language, PypiMirror,
    Settings, ThemeMode,
};
use basalt_engines::app_updater::{
    APP_PROJECT_URL, APP_RELEASES_LATEST_URL, AppUpdateCheckResult, check_app_update,
    stage_app_update,
};
use basalt_engines::basalt::{LocalModel, discover_basalt_build, discover_local_models};
use basalt_engines::basalt_config::{
    EditableBasaltConfig, join_cli_tokens, sync_config_before_launch,
};
use basalt_engines::contract::{EngineBuild, EngineId};
use basalt_engines::python_env::{
    PythonEnvReport, UvSource, download_uv_binary, inspect_python_env, install_with_system_pip,
    install_with_uv, resolve_uv,
};
use basalt_engines::raw_args::build_raw_launch;
use basalt_engines::supervisor::{EngineStatus, Supervisor};
use basalt_engines::toolchain::{
    CliAuthStatus, GITHUB_CREATE_TOKEN_URL, HF_CREATE_TOKEN_URL, ToolAvailability, ToolchainReport,
    authenticate_gh_with_token, authenticate_hf_with_token, install_hfd_script,
    plan_model_download, probe_toolchain,
};
use basalt_engines::updater::{
    GithubMirrorOptions, InstalledBasalt, UpdateCheckResult, UpdateLayout, check_latest_release,
    detect_update_layout, download_and_install_release, infer_local_version,
};
use basalt_gateway::client::spawn_fetch_models;
use basalt_gateway::{
    GatewayHandle, GatewayKeyEntry, GatewayRuntimeSnapshot, UpstreamTarget,
    start_gateway_on_with_host,
};
use basalt_platform::dialog::{
    open_url_in_browser, resolve_basalt_exe_in_dir, reveal_in_file_manager, spawn_pick_config_file,
    spawn_pick_folder, spawn_pick_model_file, spawn_pick_uv_exe, spawn_save_json_file,
    spawn_save_log_file,
};
use basalt_platform::hardware::{HardwareSnapshot, TelemetryHistory, probe_hardware};
use basalt_platform::job::{resolve_relaunch_exe, spawn_detached_exe};
use basalt_platform::net::{local_ipv4_addresses, preferred_display_host};
use basalt_platform::single_instance::{SingleInstance, acquire};
use basalt_platform::tray::{
    TrayAction, TrayHandle, TrayLabels, apply_app_icon_to_main_windows, set_launch_at_startup,
    set_main_windows_visible, spawn_tray,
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
mod taskbar_progress;
use api_models::ConfigAliasChange;
use basalt_ui::components::{
    Button, ButtonSize, ButtonVariant, Card, NavItem, SegmentOption, segmented_track,
};
use basalt_ui::metrics::MetricTile;
use basalt_ui::text_input::TextInput;
use basalt_ui::theme::{self, UiFont};
use chat::ChatPane;
use config_editor::{ConfigEditorPane, GpuChoice};
use config_studio::{ConfigStudio, PresetBindingRequest, PresetSummary, StudioContext};
use gpui::{
    App, AppContext, Bounds, ClipboardItem, Context, Entity, InteractiveElement, IntoElement,
    ParentElement, Render, ScrollHandle, StatefulInteractiveElement, Styled, TitlebarOptions,
    Window, WindowBounds, WindowOptions, div,
};
use hub::HubPane;
use lifecycle::ApiRuntime;
use models_workspace::{
    ConfigFactsCache, DEFAULT_ESTIMATE_CONTEXT, ModelsFilter, ModelsSort, WorkspaceRow,
    derive_quantization, filter_and_sort, filter_counts, fmt_gib, fmt_mib_gib,
    format_context_label, format_label, read_config_facts,
};
use monitor::MonitorState;
use parking_lot::Mutex;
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
}

impl BasaltShell {
    #[expect(
        clippy::too_many_lines,
        clippy::too_many_arguments,
        reason = "initializes shell entities, tray flags, and polling loop"
    )]
    fn new(
        settings: Settings,
        settings_path: Option<PathBuf>,
        presets: PresetStore,
        presets_path: Option<PathBuf>,
        supervisor: Supervisor,
        handoff_exit: Arc<AtomicBool>,
        close_to_tray_flag: Arc<AtomicBool>,
        force_quit_flag: Arc<AtomicBool>,
        tray_actions: Arc<Mutex<Vec<TrayAction>>>,
        tray_handle: Option<TrayHandle>,
        gateway: Option<GatewayHandle>,
        api_runtime: ApiRuntime,
        cx: &mut Context<Self>,
    ) -> Self {
        apply_visual_settings(&settings);

        let initial_exe = settings.basalt_exe_path.clone().unwrap_or_default();
        let initial_args = settings.custom_launch_args.clone();
        let initial_models_dir = settings.models_dir.clone().unwrap_or_default();
        let initial_download_dir = settings.models_download_dir.clone().unwrap_or_default();
        let initial_gateway_host = settings.gateway_host.clone();
        let initial_gateway_port = settings.gateway_port.to_string();
        let initial_uv_path = settings.uv_exe_path.clone().unwrap_or_default();
        let endpoint = settings.gateway_endpoint();
        let first_enabled_key = settings.enabled_api_keys().into_iter().next();
        let exe_input = cx.new(|cx| {
            TextInput::new(
                "input-basalt-exe",
                initial_exe,
                rust_i18n::t!("launcher.exe_placeholder").into_owned(),
                cx,
            )
        });
        let args_input = cx.new(|cx| {
            TextInput::new(
                "input-basalt-args",
                initial_args,
                rust_i18n::t!("launcher.args_placeholder").into_owned(),
                cx,
            )
        });
        let models_dir_input = cx.new(|cx| {
            TextInput::new(
                "input-models-dir",
                initial_models_dir.clone(),
                rust_i18n::t!("models.dir_placeholder").into_owned(),
                cx,
            )
        });
        let models_download_dir_input = cx.new(|cx| {
            TextInput::new(
                "input-models-download-dir",
                initial_download_dir.clone(),
                rust_i18n::t!("toolchain.download_dir_placeholder").into_owned(),
                cx,
            )
        });
        let gateway_host_input = cx.new(|cx| {
            TextInput::new(
                "input-gateway-host",
                initial_gateway_host,
                rust_i18n::t!("settings.gateway_host_placeholder").into_owned(),
                cx,
            )
        });
        let gateway_port_input = cx.new(|cx| {
            TextInput::new(
                "input-gateway-port",
                initial_gateway_port,
                rust_i18n::t!("settings.gateway_port_placeholder").into_owned(),
                cx,
            )
        });
        let api_key_name_input = cx.new(|cx| {
            TextInput::new(
                "input-api-key-name",
                String::new(),
                rust_i18n::t!("settings.apikey_name_placeholder").into_owned(),
                cx,
            )
        });
        let uv_path_input = cx.new(|cx| {
            TextInput::new(
                "input-uv-path",
                initial_uv_path,
                rust_i18n::t!("settings.uv_path_placeholder").into_owned(),
                cx,
            )
        });
        let preset_name_input = cx.new(|cx| {
            TextInput::new(
                "input-preset-name",
                String::new(),
                rust_i18n::t!("preset.new_placeholder").into_owned(),
                cx,
            )
        });
        let chat_pane = cx.new(|cx| ChatPane::new(endpoint, first_enabled_key, cx));
        let github_mirror_input = cx.new(|cx| {
            TextInput::new(
                "settings-github-mirror",
                settings.github_custom_mirror.clone(),
                "https://gh-proxy.com",
                cx,
            )
        });
        let gh_token_input = cx.new(|cx| {
            TextInput::new(
                "settings-gh-token",
                String::new(),
                rust_i18n::t!("auth.gh_token_placeholder").into_owned(),
                cx,
            )
        });
        let hf_token_input = cx.new(|cx| {
            TextInput::new(
                "settings-hf-token",
                String::new(),
                rust_i18n::t!("auth.hf_token_placeholder").into_owned(),
                cx,
            )
        });
        let config_editor_alias_events: Arc<Mutex<Vec<ConfigAliasChange>>> =
            Arc::new(Mutex::new(Vec::new()));
        let config_editor =
            cx.new(|cx| ConfigEditorPane::new(Arc::clone(&config_editor_alias_events), cx));
        let preset_binding_requests: Arc<Mutex<Vec<PresetBindingRequest>>> =
            Arc::new(Mutex::new(Vec::new()));
        let config_studio = cx.new(|cx| {
            ConfigStudio::new(
                Arc::clone(&config_editor_alias_events),
                Arc::clone(&preset_binding_requests),
                cx,
            )
        });
        let api_alias_input = cx.new(|cx| {
            TextInput::new(
                "input-api-alias",
                "",
                rust_i18n::t!("api_models.alias_placeholder").into_owned(),
                cx,
            )
        });
        let models_search_input = cx.new(|cx| {
            TextInput::new(
                "input-models-search",
                String::new(),
                rust_i18n::t!("models.search_placeholder").into_owned(),
                cx,
            )
        });
        let pending_config_file: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));

        let telemetry = Arc::new(Mutex::new(LiveTelemetry::default()));
        let engine_active_flag = Arc::new(AtomicBool::new(false));
        let pending_exe_folder: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
        let pending_models_folder: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
        let pending_download_dir_folder: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
        let pending_import_model: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
        let pending_uv_exe: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
        let pending_log_export_notice: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let pending_python_env_report: Arc<Mutex<Option<PythonEnvReport>>> =
            Arc::new(Mutex::new(None));
        let pending_python_install_result: Arc<Mutex<Option<Result<(), String>>>> =
            Arc::new(Mutex::new(None));

        // Online hub wiring: completed downloads feed the persistent library, the target
        // directory mirrors the configured models folder, and the hardware budget
        // (free VRAM MiB, available RAM MiB) is refreshed by the polling loop.
        let completed_downloads: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        let effective_dl_dir = if !initial_download_dir.trim().is_empty() {
            PathBuf::from(&initial_download_dir)
        } else if !initial_models_dir.trim().is_empty() {
            PathBuf::from(&initial_models_dir)
        } else {
            basalt_platform::paths::models_dir().unwrap_or_else(|_| PathBuf::from("data/models"))
        };
        let hub_target_dir = Arc::new(Mutex::new(effective_dl_dir));
        let hub_download_dir_configured =
            Arc::new(AtomicBool::new(!initial_download_dir.trim().is_empty()));
        let hub_open_settings_requested = Arc::new(AtomicBool::new(false));
        let hub_download_sources = Arc::new(Mutex::new(settings.normalized_download_sources()));
        let hub_toolchain_report: Arc<Mutex<Option<ToolchainReport>>> = Arc::new(Mutex::new(None));
        let hub_pane = cx.new(|cx| {
            HubPane::new(
                Arc::clone(&completed_downloads),
                Arc::clone(&hub_target_dir),
                Arc::clone(&hub_download_dir_configured),
                Arc::clone(&hub_open_settings_requested),
                Arc::clone(&hub_download_sources),
                Arc::clone(&hub_toolchain_report),
                cx,
            )
        });

        spawn_telemetry_sampler(
            Arc::clone(&telemetry),
            Arc::clone(&engine_active_flag),
            settings.basalt_exe_path.clone(),
            settings.models_dir.clone(),
        );

        let initial_status = supervisor.status();
        let initial_log_count = supervisor.logs().len();
        let initial_monitor_columns = settings.monitor_visible_columns.clone();
        let models_source_open_default = settings.library_models.is_empty();
        let mut shell = Self {
            page: Page::Workbench,
            settings,
            settings_path,
            presets,
            presets_path,
            active_preset_name: None,
            active_config_path: None,
            preset_editing: false,
            preset_menu_open: false,
            preset_naming: None,
            preset_name_input,
            confirm_delete_preset: None,
            pending_config_file,
            config_editor,
            config_editor_alias_events,
            config_studio,
            preset_binding_requests,
            api_runtime,
            api_alias_input,
            api_alias_edit: None,
            api_help_open: false,
            api_notice: None,
            last_api_generation: 0,
            supervisor,
            handoff_exit,
            close_to_tray_flag,
            force_quit_flag,
            tray_actions,
            _tray_handle: tray_handle,
            gateway,
            telemetry,
            engine_active_flag,
            exe_input,
            args_input,
            models_dir_input,
            models_download_dir_input,
            gateway_host_input,
            gateway_port_input,
            api_key_name_input,
            uv_path_input,
            github_mirror_input,
            gh_token_input,
            hf_token_input,
            gh_auth_busy: false,
            hf_auth_busy: false,
            gh_auth_notice: None,
            hf_auth_notice: None,
            pending_gh_auth: Arc::new(Mutex::new(None)),
            pending_hf_auth: Arc::new(Mutex::new(None)),
            toolchain_report: None,
            toolchain_probing: false,
            pending_toolchain: Arc::new(Mutex::new(None)),
            hfd_installing: false,
            pending_hfd_install: Arc::new(Mutex::new(None)),
            pending_exe_folder,
            pending_models_folder,
            pending_download_dir_folder,
            pending_import_model,
            pending_uv_exe,
            pending_log_export_notice,
            pending_monitor_export_notice: Arc::new(Mutex::new(None)),
            monitor: MonitorState::with_visible_columns(&initial_monitor_columns),
            local_ipv4s: local_ipv4_addresses(),
            gateway_models: Vec::new(),
            pending_gateway_models: Arc::new(Mutex::new(None)),
            last_gateway_req_count: 0,
            last_in_flight_count: 0,
            taskbar_progress: TaskbarProgressSync::default(),
            anim_phase: 0,
            python_env_report: None,
            python_env_probing: false,
            python_env_probed_for: None,
            pending_python_env_report,
            python_install_running: false,
            pending_python_install_result,
            uv_download_confirm_open: false,
            update_checking: false,
            update_installing: false,
            update_stage: None,
            update_check: None,
            update_notice: None,
            pending_update_check: Arc::new(Mutex::new(None)),
            pending_update_stage: Arc::new(Mutex::new(None)),
            pending_update_install: Arc::new(Mutex::new(None)),
            app_update_checking: false,
            app_update_check_automatic: false,
            app_update_installing: false,
            app_update_stage: None,
            app_update_check: None,
            app_update_notice: None,
            pending_app_update_check: Arc::new(Mutex::new(None)),
            pending_app_update_stage: Arc::new(Mutex::new(None)),
            pending_app_update_ready: Arc::new(Mutex::new(None)),
            last_app_update_auto_attempt_ms: 0,
            selected_model: None,
            selected_model_group: None,
            model_cascader_open: false,
            model_cascader_pos: None,
            model_cascader_hovered_group: None,
            chat_pane,
            models_sub_tab: ModelsSubTab::default(),
            models_search_input,
            models_search_query: String::new(),
            models_filter: ModelsFilter::default(),
            models_sort: ModelsSort::default(),
            models_workspace_selected: None,
            models_cmd_open: false,
            models_source_open: models_source_open_default,
            config_facts_cache: Mutex::new(BTreeMap::new()),
            hub_pane,
            completed_downloads,
            hub_target_dir,
            hub_download_dir_configured,
            hub_open_settings_requested,
            hub_download_sources,
            hub_toolchain_report,
            last_telemetry_gen: 0,
            last_status: initial_status,
            last_log_count: initial_log_count,
            main_scroll_handle: ScrollHandle::new(),
            notice: None,
            logs_notice: None,
            settings_notice: None,
        };

        // Lightweight UI refresh loop: checks generation counters without doing any I/O on the UI
        // thread.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
                let keep_going = this
                    .update(cx, |shell, cx| {
                        let mut dirty = false;

                        let exe_ctx = shell.effective_basalt_exe_path(cx);
                        shell.api_runtime.update_context(
                            exe_ctx,
                            shell.presets.clone(),
                            shell.settings.gateway_port,
                        );
                        shell
                            .api_runtime
                            .set_active_config(shell.effective_config_path());

                        let editor_alias_events =
                            std::mem::take(&mut *shell.config_editor_alias_events.lock());
                        for event in editor_alias_events {
                            shell.api_runtime.apply_config_alias_event(
                                &event.config_path,
                                &event.alias,
                                None,
                            );
                            dirty = true;
                        }
                        let binding_requests =
                            std::mem::take(&mut *shell.preset_binding_requests.lock());
                        for request in binding_requests {
                            let as_str = request.config_path.to_string_lossy().into_owned();
                            let _ = shell.presets.set_preset_config_path(
                                &request.model_path,
                                &request.preset_name,
                                Some(&as_str),
                            );
                            shell.persist_presets();
                            if shell
                                .selected_model
                                .as_deref()
                                .is_some_and(|m| m == request.model_path.as_path())
                            {
                                shell.active_config_path = shell.effective_config_path();
                            }
                            dirty = true;
                        }
                        let runtime_alias_events = shell.api_runtime.take_alias_events();
                        for event in runtime_alias_events {
                            let path = event.config_path;
                            let alias = event.alias;
                            shell.config_editor.update(cx, |editor, cx| {
                                editor.sync_external_alias(&path, &alias, cx);
                            });
                            shell.config_studio.update(cx, |studio, cx| {
                                studio.sync_external_alias(&path, &alias, cx);
                            });
                        }
                        let api_gen = shell.api_runtime.generation();
                        if api_gen != shell.last_api_generation {
                            shell.last_api_generation = api_gen;
                            dirty = true;
                        }

                        if shell.preset_naming.is_some()
                            && shell
                                .preset_name_input
                                .update(cx, |input, _| input.take_submitted())
                        {
                            shell.submit_preset_naming(cx);
                            dirty = true;
                        }

                        if shell.api_alias_edit.is_some()
                            && shell
                                .api_alias_input
                                .update(cx, |input, _| input.take_submitted())
                            && let Some(target) = shell.api_alias_edit.clone()
                        {
                            let hash = match target {
                                ApiAliasEditTarget::Workbench { hash }
                                | ApiAliasEditTarget::Model { hash } => hash,
                            };
                            shell.save_api_alias(&hash, cx);
                            dirty = true;
                        }

                        let picked_exe_dir = shell.pending_exe_folder.lock().take();
                        if let Some(dir) = picked_exe_dir {
                            let resolved = resolve_basalt_exe_in_dir(&dir);
                            let path_str = resolved.to_string_lossy().into_owned();
                            shell.exe_input.update(cx, |input, cx| {
                                input.set_text(path_str.clone(), cx);
                            });
                            shell.settings.basalt_exe_path = Some(path_str);
                            shell.persist_settings();
                            shell.rescan_models(cx);
                            dirty = true;
                        }

                        let picked_models_dir = shell.pending_models_folder.lock().take();
                        if let Some(dir) = picked_models_dir {
                            let path_str = dir.to_string_lossy().into_owned();
                            shell.models_dir_input.update(cx, |input, cx| {
                                input.set_text(path_str.clone(), cx);
                            });
                            shell.settings.models_dir = Some(path_str);
                            shell.persist_settings();
                            // Only update hub download dir if user has not set an explicit download dir.
                            if shell
                                .settings
                                .models_download_dir
                                .as_deref()
                                .map_or("", str::trim)
                                .is_empty()
                            {
                                *shell.hub_target_dir.lock() = dir;
                            }
                            shell.rescan_models(cx);
                            dirty = true;
                        }

                        let picked_dl_dir = shell.pending_download_dir_folder.lock().take();
                        if let Some(dir) = picked_dl_dir {
                            let path_str = dir.to_string_lossy().into_owned();
                            shell.models_download_dir_input.update(cx, |input, cx| {
                                input.set_text(path_str.clone(), cx);
                            });
                            shell.settings.models_download_dir = Some(path_str);
                            shell.persist_settings();
                            *shell.hub_target_dir.lock() = dir;
                            shell
                                .hub_download_dir_configured
                                .store(true, Ordering::Relaxed);
                            shell.settings_notice =
                                Some(rust_i18n::t!("toolchain.download_dir_saved").into_owned());
                            dirty = true;
                        }

                        let picked_model = shell.pending_import_model.lock().take();
                        if let Some(model_path) = picked_model {
                            // A single imported file is added straight into the persistent model
                            // library and selected immediately; the models folder field is left
                            // untouched so sequential multi-directory scanning keeps working.
                            shell.add_model_to_library(model_path.clone(), cx);
                            shell.select_model_path(model_path, cx);
                            dirty = true;
                        }

                        // Any file finished by the online hub is promoted into the persistent
                        // model library so it shows up in the local tab and workbench picker.
                        let completed: Vec<PathBuf> =
                            shell.completed_downloads.lock().drain(..).collect();
                        for path in completed {
                            shell.add_model_to_library(path, cx);
                            dirty = true;
                        }

                        if shell
                            .hub_open_settings_requested
                            .swap(false, Ordering::Relaxed)
                        {
                            shell.page = Page::Settings;
                            dirty = true;
                        }

                        let (telemetry_gen, discovered_exe) = {
                            let guard = shell.telemetry.lock();
                            (guard.generation, guard.discovered_exe.clone())
                        };
                        let status = shell.supervisor.status();
                        let log_count = shell.supervisor.logs().len();

                        let running = matches!(
                            status,
                            EngineStatus::Starting { .. } | EngineStatus::Ready { .. }
                        );
                        shell.engine_active_flag.store(running, Ordering::Relaxed);

                        if telemetry_gen != shell.last_telemetry_gen {
                            shell.last_telemetry_gen = telemetry_gen;
                            // Auto-fill discovered basalt.exe only when the user field is still empty.
                            if shell.exe_input.read(cx).text().trim().is_empty()
                                && let Some(build) = discovered_exe
                            {
                                let path_str = build.executable.to_string_lossy().into_owned();
                                shell.exe_input.update(cx, |input, cx| {
                                    input.set_text(path_str, cx);
                                });
                            }
                            dirty = true;
                        }
                        if status != shell.last_status {
                            if let Some(gw) = &shell.gateway {
                                match &status {
                                    EngineStatus::Ready { model_name, port } => {
                                        gw.set_upstream(Some(UpstreamTarget {
                                            port: *port,
                                            model_name: model_name.clone(),
                                        }));
                                        shell.refresh_gateway_models();
                                    }
                                    EngineStatus::Idle | EngineStatus::Failed { .. } => {
                                        gw.set_upstream(None);
                                        shell.gateway_models.clear();
                                    }
                                    EngineStatus::Starting { .. } => {}
                                }
                            }
                            shell.last_status = status;
                            dirty = true;
                        }
                        let export_msg = shell.pending_log_export_notice.lock().take();
                        if let Some(export_msg) = export_msg {
                            shell.logs_notice = Some(export_msg);
                            dirty = true;
                        }

                        let picked_cfg = shell.pending_config_file.lock().take();
                        if let Some(cfg_path) = picked_cfg {
                            shell.bind_config_path(Some(cfg_path), cx);
                            dirty = true;
                        }

                        let picked_uv = shell.pending_uv_exe.lock().take();
                        if let Some(uv_path) = picked_uv {
                            let path_str = uv_path.to_string_lossy().into_owned();
                            shell.uv_path_input.update(cx, |input, cx| {
                                input.set_text(path_str.clone(), cx);
                            });
                            shell.settings.uv_exe_path = Some(path_str);
                            shell.persist_settings();
                            shell.settings_notice =
                                Some(rust_i18n::t!("settings.uv_saved").into_owned());
                            dirty = true;
                        }

                        let env_report = shell.pending_python_env_report.lock().take();
                        if let Some(report) = env_report {
                            shell.python_env_report = Some(report);
                            shell.python_env_probing = false;
                            dirty = true;
                        }

                        let install_result = shell.pending_python_install_result.lock().take();
                        if let Some(res) = install_result {
                            shell.python_install_running = false;
                            match res {
                                Ok(()) => {
                                    shell.notice =
                                        Some(rust_i18n::t!("pyenv.install_ok").into_owned());
                                }
                                Err(err) => {
                                    shell.notice = Some(format!(
                                        "{}: {err}",
                                        rust_i18n::t!("pyenv.install_failed")
                                    ));
                                }
                            }
                            shell.probe_python_env(cx);
                            dirty = true;
                        }

                        // Auto-probe Basalt's Python `.venv` whenever the active executable changes.
                        let active_exe_key = shell.effective_basalt_exe_path(cx);
                        if active_exe_key != shell.python_env_probed_for
                            && !shell.python_env_probing
                            && !shell.python_install_running
                        {
                            shell.python_env_probed_for = active_exe_key;
                            shell.probe_python_env(cx);
                            dirty = true;
                        }

                        let pending_tray: Vec<TrayAction> = {
                            let mut queue = shell.tray_actions.lock();
                            std::mem::take(&mut *queue)
                        };
                        for action in pending_tray {
                            match action {
                                TrayAction::OpenWindow => {
                                    set_main_windows_visible(true);
                                }
                                TrayAction::StopEngine => {
                                    shell.stop_engine(cx);
                                    dirty = true;
                                }
                                TrayAction::Quit => {
                                    shell.force_quit_flag.store(true, Ordering::Relaxed);
                                    shell.stop_engine(cx);
                                    cx.quit();
                                    return;
                                }
                            }
                        }

                        let fetched_models = shell.pending_gateway_models.lock().take();
                        if let Some(models) = fetched_models {
                            if let Some(first_id) = models.first()
                                && let Some(gw) = &shell.gateway
                                && let Some(mut target) = gw.upstream()
                                && target.model_name != *first_id
                            {
                                target.model_name.clone_from(first_id);
                                gw.set_upstream(Some(target));
                            }
                            shell.gateway_models = models;
                            dirty = true;
                        }

                        let tc_res = shell.pending_toolchain.lock().take();
                        if let Some(report) = tc_res {
                            shell.toolchain_probing = false;
                            *shell.hub_toolchain_report.lock() = Some(report.clone());
                            shell.toolchain_report = Some(report);
                            dirty = true;
                        }
                        let hfd_res = shell.pending_hfd_install.lock().take();
                        if let Some(res) = hfd_res {
                            shell.hfd_installing = false;
                            match res {
                                Ok(path) => {
                                    shell.settings_notice = Some(format!(
                                        "{}: {}",
                                        rust_i18n::t!("toolchain.hfd_installed_notice"),
                                        path.display()
                                    ));
                                    shell.probe_toolchain_async(cx);
                                }
                                Err(err) => {
                                    shell.settings_notice = Some(format!(
                                        "{}: {err}",
                                        rust_i18n::t!("toolchain.hfd_install_failed")
                                    ));
                                }
                            }
                            dirty = true;
                        }

                        let gh_auth_res = shell.pending_gh_auth.lock().take();
                        if let Some(res) = gh_auth_res {
                            shell.gh_auth_busy = false;
                            match res {
                                Ok(summary) => {
                                    shell.gh_auth_notice = Some(format!("✓ {summary}"));
                                    shell.probe_toolchain_async(cx);
                                }
                                Err(err) => {
                                    shell.gh_auth_notice = Some(format!("✕ {err}"));
                                }
                            }
                            dirty = true;
                        }
                        let hf_auth_res = shell.pending_hf_auth.lock().take();
                        if let Some(res) = hf_auth_res {
                            shell.hf_auth_busy = false;
                            match res {
                                Ok(summary) => {
                                    shell.hf_auth_notice = Some(format!("✓ {summary}"));
                                    shell.probe_toolchain_async(cx);
                                }
                                Err(err) => {
                                    shell.hf_auth_notice = Some(format!("✕ {err}"));
                                }
                            }
                            dirty = true;
                        }

                        let upd_stage = shell.pending_update_stage.lock().take();
                        if let Some(stage) = upd_stage {
                            shell.update_stage = Some(stage);
                            dirty = true;
                        }
                        let upd_check = shell.pending_update_check.lock().take();
                        if let Some(result) = upd_check {
                            shell.update_checking = false;
                            shell.update_check = Some(result);
                            dirty = true;
                        }
                        let upd_install = shell.pending_update_install.lock().take();
                        if let Some(result) = upd_install {
                            shell.update_installing = false;
                            shell.update_stage = None;
                            match result {
                                Ok(installed) => {
                                    let exe_str =
                                        installed.executable.to_string_lossy().into_owned();
                                    shell.exe_input.update(cx, |input, cx| {
                                        input.set_text(exe_str.clone(), cx);
                                    });
                                    shell.settings.basalt_exe_path = Some(exe_str);
                                    shell.persist_settings();
                                    shell.python_env_probed_for = None;
                                    shell.update_notice = Some(if installed.is_new_sibling_dir {
                                        format!(
                                            "{} {} ({}) → {}",
                                            rust_i18n::t!("updater.installed_sibling_notice"),
                                            installed.tag_name,
                                            installed.transport.label(),
                                            installed.install_dir.display()
                                        )
                                    } else {
                                        format!(
                                            "{} {} ({}) → {}",
                                            rust_i18n::t!("updater.installed_inplace_notice"),
                                            installed.tag_name,
                                            installed.transport.label(),
                                            installed.install_dir.display()
                                        )
                                    });
                                    shell.check_basalt_update(cx);
                                }
                                Err(err) => {
                                    shell.update_notice = Some(format!(
                                        "{}: {err}",
                                        rust_i18n::t!("updater.install_failed_notice")
                                    ));
                                }
                            }
                            dirty = true;
                        }

                        let app_upd_stage = shell.pending_app_update_stage.lock().take();
                        if let Some(stage) = app_upd_stage {
                            shell.app_update_stage = Some(stage);
                            dirty = true;
                        }
                        let app_upd_check = shell.pending_app_update_check.lock().take();
                        if let Some(result) = app_upd_check {
                            shell.app_update_checking = false;
                            let was_automatic = shell.app_update_check_automatic;
                            shell.app_update_check_automatic = false;
                            shell.app_update_stage = None;
                            let failed = result.is_err();
                            // Only scheduled automatic checks may auto-download; manual checks
                            // just report the result and leave installing to the explicit button.
                            let auto_install = was_automatic
                                && match &result {
                                    Ok(res) => {
                                        res.update_available && shell.settings.app_auto_update
                                    }
                                    Err(_) => false,
                                };
                            shell.app_update_check = Some(result);
                            if auto_install {
                                shell.install_app_update(cx);
                            } else if failed {
                                let detail = match shell.app_update_check.as_ref() {
                                    Some(Err(err)) => err.clone(),
                                    _ => String::new(),
                                };
                                let msg = format!(
                                    "{}: {detail}",
                                    rust_i18n::t!("settings.app_update_check_failed")
                                );
                                shell.app_update_notice = Some(msg.clone());
                                shell.settings_notice = Some(msg);
                            }
                            dirty = true;
                        }
                        let app_upd_ready = shell.pending_app_update_ready.lock().take();
                        if let Some(result) = app_upd_ready {
                            shell.app_update_installing = false;
                            shell.app_update_stage = None;
                            match result {
                                Ok(staged_exe) => {
                                    shell.apply_staged_app_update(staged_exe, cx);
                                }
                                Err(err) => {
                                    let msg = format!(
                                        "{}: {err}",
                                        rust_i18n::t!("settings.app_update_install_failed")
                                    );
                                    shell.app_update_notice = Some(msg.clone());
                                    shell.settings_notice = Some(msg);
                                }
                            }
                            dirty = true;
                        }
                        if shell.settings.app_auto_check_updates
                            && !shell.app_update_checking
                            && !shell.app_update_installing
                        {
                            let now_ms = current_unix_ms();
                            let last_ms = shell
                                .settings
                                .app_update_last_check_unix_ms
                                .max(shell.last_app_update_auto_attempt_ms);
                            if now_ms.saturating_sub(last_ms) >= APP_AUTO_CHECK_INTERVAL_MS {
                                shell.check_app_update(cx, true);
                                dirty = true;
                            }
                        }

                        let monitor_export_msg = shell.pending_monitor_export_notice.lock().take();
                        if let Some(msg) = monitor_export_msg {
                            shell.monitor.export_notice = Some(msg);
                            dirty = true;
                        }
                        if let Some(gw) = &shell.gateway {
                            let req_count = gw.summary().total_requests;
                            if req_count != shell.last_gateway_req_count {
                                shell.last_gateway_req_count = req_count;
                                dirty = true;
                            }
                            let in_flight_count = gw.in_flight_requests().len();
                            if in_flight_count > 0 {
                                shell.anim_phase = shell.anim_phase.wrapping_add(1);
                                dirty = true;
                            } else if shell.last_in_flight_count > 0 {
                                dirty = true;
                            }
                            shell.last_in_flight_count = in_flight_count;
                        }
                        // Mirror gateway inference activity into the native taskbar progress
                        // indicator; the platform call only fires when the state changes.
                        let chat_in_flight = shell
                            .gateway
                            .as_ref()
                            .is_some_and(GatewayHandle::has_in_flight_chat_requests);
                        shell.taskbar_progress.sync(chat_in_flight);

                        if log_count != shell.last_log_count {
                            shell.last_log_count = log_count;
                            dirty = true;
                        }
                        let gpus: Vec<GpuChoice> = shell
                            .telemetry
                            .lock()
                            .hardware
                            .gpus
                            .iter()
                            .map(|g| GpuChoice {
                                index: u32::try_from(g.index).unwrap_or(0),
                                name: g.name.clone(),
                                vram_total_mib: g.total_vram_mib,
                            })
                            .collect();
                        if !gpus.is_empty() {
                            shell
                                .config_editor
                                .update(cx, |editor, cx| editor.set_gpus(gpus.clone(), cx));
                            shell
                                .config_studio
                                .update(cx, |studio, cx| studio.set_gpus(gpus, cx));
                        }
                        if shell
                            .config_studio
                            .update(cx, |studio, _| studio.take_back_request())
                        {
                            shell.page = Page::Models;
                            dirty = true;
                        }
                        if shell.page == Page::Config {
                            shell.sync_config_studio_context(cx);
                            shell.config_studio.update(cx, ConfigStudio::tick);
                        }
                        // Mirror the workspace search box into shell state so the list
                        // re-filters live without per-keystroke shell updates.
                        let search_query = shell.models_search_input.read(cx).text().to_owned();
                        if search_query != shell.models_search_query {
                            shell.models_search_query = search_query;
                            dirty = true;
                        }
                        if shell
                            .models_workspace_selected
                            .as_deref()
                            .is_some_and(|path| {
                                !shell.settings.library_models.iter().any(|entry| {
                                    entry.eq_ignore_ascii_case(&path.to_string_lossy())
                                })
                            })
                        {
                            shell.models_workspace_selected = None;
                            dirty = true;
                        }

                        if dirty {
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !keep_going {
                    break;
                }
            }
        })
        .detach();

        if matches!(shell.last_status, EngineStatus::Ready { .. }) {
            shell.refresh_gateway_models();
        }
        shell.check_basalt_update(cx);
        shell.probe_toolchain_async(cx);
        shell
    }

    fn github_mirror_options(&self) -> GithubMirrorOptions {
        GithubMirrorOptions {
            prefer_gh_cli: self.settings.github_prefer_gh_cli,
            mirror_prefix: self.settings.github_mirror_prefix(),
        }
    }

    fn probe_toolchain_async(&mut self, cx: &mut Context<Self>) {
        if self.toolchain_probing {
            return;
        }
        self.toolchain_probing = true;
        let user_uv = self.settings.uv_exe_path.clone();
        let bundled_uv = basalt_platform::paths::bundled_uv_exe().ok();
        let bundled_hfd = basalt_platform::paths::bundled_hfd_script().ok();
        let sink = Arc::clone(&self.pending_toolchain);
        basalt_platform::spawn_thread("basalt-toolchain-probe", move || {
            let report = probe_toolchain(
                user_uv.as_deref(),
                bundled_uv.as_deref(),
                bundled_hfd.as_deref(),
            );
            *sink.lock() = Some(report);
        });
        cx.notify();
    }

    fn install_hfd_async(&mut self, cx: &mut Context<Self>) {
        if self.hfd_installing {
            return;
        }
        let Ok(dest) = basalt_platform::paths::bundled_hfd_script() else {
            return;
        };
        self.hfd_installing = true;
        let sink = Arc::clone(&self.pending_hfd_install);
        basalt_platform::spawn_thread("basalt-install-hfd", move || {
            let res = install_hfd_script(&dest);
            *sink.lock() = Some(res);
        });
        cx.notify();
    }

    fn submit_gh_token_auth(&mut self, cx: &mut Context<Self>) {
        if self.gh_auth_busy {
            return;
        }
        let token = self.gh_token_input.read(cx).text().trim().to_owned();
        // Immediately wipe token from UI input state; never persist or log.
        self.gh_token_input
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        if token.is_empty() {
            self.gh_auth_notice = Some(rust_i18n::t!("auth.token_empty_err").into_owned());
            cx.notify();
            return;
        }
        self.gh_auth_busy = true;
        self.gh_auth_notice = Some(rust_i18n::t!("auth.verifying").into_owned());
        let sink = Arc::clone(&self.pending_gh_auth);
        basalt_platform::spawn_thread("basalt-gh-auth", move || {
            let res = authenticate_gh_with_token(&token);
            *sink.lock() = Some(res);
        });
        cx.notify();
    }

    fn submit_hf_token_auth(&mut self, cx: &mut Context<Self>) {
        if self.hf_auth_busy {
            return;
        }
        let token = self.hf_token_input.read(cx).text().trim().to_owned();
        // Immediately wipe token from UI input state; never persist or log.
        self.hf_token_input
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        if token.is_empty() {
            self.hf_auth_notice = Some(rust_i18n::t!("auth.token_empty_err").into_owned());
            cx.notify();
            return;
        }
        let hf_avail = self
            .toolchain_report
            .as_ref()
            .map_or(ToolAvailability::Missing, |r| r.hf.clone());
        self.hf_auth_busy = true;
        self.hf_auth_notice = Some(rust_i18n::t!("auth.verifying").into_owned());
        let sink = Arc::clone(&self.pending_hf_auth);
        basalt_platform::spawn_thread("basalt-hf-auth", move || {
            let res = authenticate_hf_with_token(&hf_avail, &token);
            *sink.lock() = Some(res);
        });
        cx.notify();
    }

    fn set_github_mirror(&mut self, mirror: GithubMirror, cx: &mut Context<Self>) {
        self.settings.github_mirror = mirror;
        self.persist_settings();
        cx.notify();
    }

    fn set_github_prefer_gh(&mut self, prefer: bool, cx: &mut Context<Self>) {
        self.settings.github_prefer_gh_cli = prefer;
        self.persist_settings();
        cx.notify();
    }

    fn save_github_custom_mirror(&mut self, cx: &mut Context<Self>) {
        let raw = self.github_mirror_input.read(cx).text().trim().to_owned();
        self.settings.github_custom_mirror = raw;
        self.settings.github_mirror = GithubMirror::Custom;
        self.persist_settings();
        self.settings_notice = Some(rust_i18n::t!("settings.github_mirror_saved").into_owned());
        cx.notify();
    }

    fn pick_models_download_folder(&mut self, cx: &mut Context<Self>) {
        let sink = Arc::clone(&self.pending_download_dir_folder);
        let initial = self
            .models_download_dir_input
            .read(cx)
            .text()
            .trim()
            .to_owned();
        let initial_path = (!initial.is_empty()).then(|| PathBuf::from(initial));
        spawn_pick_folder(
            rust_i18n::t!("toolchain.download_dir_label").into_owned(),
            initial_path,
            move |picked| {
                if let Some(dir) = picked {
                    *sink.lock() = Some(dir);
                }
            },
        );
    }

    fn save_models_download_dir(&mut self, cx: &mut Context<Self>) {
        let raw = self
            .models_download_dir_input
            .read(cx)
            .text()
            .trim()
            .to_owned();
        self.settings.models_download_dir = (!raw.is_empty()).then_some(raw.clone());
        self.persist_settings();
        let has_dl_dir = !raw.is_empty();
        let target = if has_dl_dir {
            PathBuf::from(raw)
        } else if let Some(mdir) = self
            .settings
            .models_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            PathBuf::from(mdir)
        } else {
            basalt_platform::paths::models_dir().unwrap_or_else(|_| PathBuf::from("data/models"))
        };
        *self.hub_target_dir.lock() = target;
        self.hub_download_dir_configured
            .store(has_dl_dir, Ordering::Relaxed);
        self.settings_notice = Some(rust_i18n::t!("toolchain.download_dir_saved").into_owned());
        cx.notify();
    }

    fn toggle_download_source(&mut self, source: DownloadSourceKind, cx: &mut Context<Self>) {
        let mut list = self.settings.normalized_download_sources();
        if let Some(entry) = list.iter_mut().find(|e| e.source == source) {
            entry.enabled = !entry.enabled;
        }
        self.settings.download_sources.clone_from(&list);
        *self.hub_download_sources.lock() = list;
        self.persist_settings();
        cx.notify();
    }

    fn move_download_source(
        &mut self,
        dragged: DownloadSourceKind,
        target: DownloadSourceKind,
        cx: &mut Context<Self>,
    ) {
        if dragged == target {
            return;
        }
        let mut list = self.settings.normalized_download_sources();
        let Some(from_idx) = list.iter().position(|e| e.source == dragged) else {
            return;
        };
        let Some(to_idx) = list.iter().position(|e| e.source == target) else {
            return;
        };
        let item = list.remove(from_idx);
        list.insert(to_idx, item);
        self.settings.download_sources.clone_from(&list);
        *self.hub_download_sources.lock() = list;
        self.persist_settings();
        cx.notify();
    }

    fn step_download_source(&mut self, idx: usize, delta: isize, cx: &mut Context<Self>) {
        let mut list = self.settings.normalized_download_sources();
        let Some(next) = idx.checked_add_signed(delta) else {
            return;
        };
        if next >= list.len() {
            return;
        }
        list.swap(idx, next);
        self.settings.download_sources.clone_from(&list);
        *self.hub_download_sources.lock() = list;
        self.persist_settings();
        cx.notify();
    }

    fn save_basalt_exe_path(&mut self, cx: &mut Context<Self>) {
        let raw = self.exe_input.read(cx).text().trim().to_owned();
        self.settings.basalt_exe_path = (!raw.is_empty()).then_some(raw);
        self.persist_settings();
        self.python_env_probed_for = None;
        self.check_basalt_update(cx);
        self.settings_notice = Some(rust_i18n::t!("launcher.saved_notice").into_owned());
        cx.notify();
    }

    fn active_basalt_exe_path(&self, cx: &Context<Self>) -> Option<PathBuf> {
        let raw = self.exe_input.read(cx).text().trim().to_owned();
        if !raw.is_empty() {
            return Some(PathBuf::from(raw));
        }
        self.telemetry
            .lock()
            .discovered_exe
            .as_ref()
            .map(|b| b.executable.clone())
    }

    fn current_basalt_version(&self, cx: &Context<Self>) -> Option<String> {
        let exe = self.active_basalt_exe_path(cx);
        let probed = self
            .telemetry
            .lock()
            .discovered_exe
            .as_ref()
            .and_then(|b| b.version.clone());
        infer_local_version(exe.as_deref(), probed.as_deref())
    }

    fn check_basalt_update(&mut self, cx: &mut Context<Self>) {
        if self.update_checking || self.update_installing {
            return;
        }
        self.update_checking = true;
        let current = self.current_basalt_version(cx);
        let opts = self.github_mirror_options();
        let sink = Arc::clone(&self.pending_update_check);
        basalt_platform::spawn_thread("basalt-update-check", move || {
            let res = check_latest_release(current.as_deref(), &opts);
            *sink.lock() = Some(res);
        });
        cx.notify();
    }

    fn install_basalt_update(&mut self, cx: &mut Context<Self>) {
        if self.update_installing {
            return;
        }
        let Some(Ok(check)) = &self.update_check else {
            return;
        };
        if !check.update_available {
            return;
        }
        let release = check.latest.clone();
        let exe = self.active_basalt_exe_path(cx);
        let fallback_dir =
            basalt_platform::paths::engines_dir().unwrap_or_else(|_| PathBuf::from("data/engines"));
        let layout = detect_update_layout(exe.as_deref(), &fallback_dir);
        let opts = self.github_mirror_options();

        // In-place overwrite replaces bin/ files, so stop a running engine first to release file locks.
        if matches!(layout, UpdateLayout::InPlaceOverwrite { .. })
            && !matches!(
                self.last_status,
                EngineStatus::Idle | EngineStatus::Failed { .. }
            )
        {
            self.stop_engine(cx);
        }

        self.update_installing = true;
        self.update_stage = Some("downloading".to_owned());
        self.update_notice = None;

        let stage_sink = Arc::clone(&self.pending_update_stage);
        let done_sink = Arc::clone(&self.pending_update_install);
        basalt_platform::spawn_thread("basalt-update-install", move || {
            let res = download_and_install_release(&release, &layout, &opts, |stage| {
                *stage_sink.lock() = Some(stage.to_owned());
            });
            *done_sink.lock() = Some(res);
        });
        cx.notify();
    }

    /// Checks GitHub Releases for a newer Basalt UI build (manual or daily automatic check).
    fn check_app_update(&mut self, cx: &mut Context<Self>, automatic: bool) {
        if self.app_update_checking || self.app_update_installing {
            return;
        }
        let now_ms = current_unix_ms();
        self.settings.app_update_last_check_unix_ms = now_ms;
        self.last_app_update_auto_attempt_ms = now_ms;
        self.persist_settings();
        self.app_update_checking = true;
        self.app_update_check_automatic = automatic;
        self.app_update_stage = None;
        self.app_update_notice = None;
        let current = APP_VERSION.to_owned();
        let opts = self.github_mirror_options();
        let sink = Arc::clone(&self.pending_app_update_check);
        basalt_platform::spawn_thread("basalt-app-update-check", move || {
            let res = check_app_update(&current, &opts);
            *sink.lock() = Some(res);
        });
        cx.notify();
    }

    /// Downloads, verifies, extracts, and stages the available Basalt UI update.
    fn install_app_update(&mut self, cx: &mut Context<Self>) {
        if self.app_update_installing || self.app_update_checking {
            return;
        }
        let Some(Ok(check)) = &self.app_update_check else {
            return;
        };
        if !check.update_available {
            return;
        }
        let release = check.latest.clone();
        let opts = self.github_mirror_options();
        let work_dir = basalt_platform::paths::data_dir()
            .unwrap_or_else(|_| PathBuf::from("data"))
            .join("updates");
        self.app_update_installing = true;
        self.app_update_stage = Some("downloading".to_owned());
        self.app_update_notice = None;
        let stage_sink = Arc::clone(&self.pending_app_update_stage);
        let done_sink = Arc::clone(&self.pending_app_update_ready);
        basalt_platform::spawn_thread("basalt-app-update-install", move || {
            let res = stage_app_update(&release, &opts, &work_dir, |stage| {
                *stage_sink.lock() = Some(stage.to_owned());
            });
            *done_sink.lock() = Some(res);
        });
        cx.notify();
    }

    fn report_app_update_failure(&mut self, message: String, cx: &mut Context<Self>) {
        self.app_update_notice = Some(message.clone());
        self.settings_notice = Some(message);
        cx.notify();
    }

    /// Replaces the running executable with `staged_exe` and relaunches into the new build.
    fn apply_staged_app_update(&mut self, staged_exe: PathBuf, cx: &mut Context<Self>) {
        let Some(current) = std::env::current_exe().ok() else {
            self.report_app_update_failure(
                rust_i18n::t!("settings.app_update_install_failed").into_owned(),
                cx,
            );
            return;
        };
        let target = resolve_app_update_target(&current);
        let Some(parent) = target.parent() else {
            self.report_app_update_failure(
                rust_i18n::t!("settings.app_update_install_failed").into_owned(),
                cx,
            );
            return;
        };
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let backup = parent.join(format!("basalt-ui.old.{stamp}.exe"));
        if let Err(err) = std::fs::rename(&target, &backup) {
            self.report_app_update_failure(
                format!(
                    "{}: {err}",
                    rust_i18n::t!("settings.app_update_install_failed")
                ),
                cx,
            );
            return;
        }
        if let Err(err) = std::fs::copy(&staged_exe, &target) {
            let _ = std::fs::rename(&backup, &target);
            self.report_app_update_failure(
                format!(
                    "{}: {err}",
                    rust_i18n::t!("settings.app_update_install_failed")
                ),
                cx,
            );
            return;
        }
        if let Some(staging_dir) = staged_exe.parent().and_then(std::path::Path::parent) {
            let _ = std::fs::remove_dir_all(staging_dir);
        }
        // Detach from the running engine (keeps model weights loaded), release the gateway
        // port, launch the freshly installed executable, and exit this UI process.
        self.handoff_exit.store(true, Ordering::Relaxed);
        self.force_quit_flag.store(true, Ordering::Relaxed);
        self.supervisor.detach();
        self.gateway = None;
        if let Err(err) = spawn_detached_exe(&target) {
            self.handoff_exit.store(false, Ordering::Relaxed);
            self.force_quit_flag.store(false, Ordering::Relaxed);
            let _ = std::fs::remove_file(&target);
            let _ = std::fs::rename(&backup, &target);
            self.report_app_update_failure(
                format!(
                    "{}: {err}",
                    rust_i18n::t!("settings.app_update_install_failed")
                ),
                cx,
            );
            return;
        }
        cx.quit();
    }

    fn set_app_auto_check(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.app_auto_check_updates = enabled;
        self.persist_settings();
        cx.notify();
    }

    fn set_app_auto_update(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.app_auto_update = enabled;
        self.persist_settings();
        cx.notify();
    }

    /// Queries `/v1/models` on the local gateway off the UI thread to populate real model IDs
    /// for the Monitor Connect panel.
    pub(crate) fn refresh_gateway_models(&self) {
        let endpoint = self.settings.gateway_endpoint();
        let api_key = self.settings.enabled_api_keys().into_iter().next();
        let sink = Arc::clone(&self.pending_gateway_models);
        spawn_fetch_models(endpoint, api_key, move |res| {
            if let Ok(models) = res {
                let ids: Vec<String> = models.into_iter().map(|m| m.id).collect();
                *sink.lock() = Some(ids);
            }
        });
    }

    fn save_command_preset(&mut self, cx: &mut Context<Self>) {
        let exe_text = self.exe_input.read(cx).text().trim().to_owned();
        let args_text = self.args_input.read(cx).text().trim().to_owned();
        self.settings.basalt_exe_path = (!exe_text.is_empty()).then_some(exe_text);
        self.settings.custom_launch_args = args_text;
        self.persist_settings();
        self.notice = Some(rust_i18n::t!("launcher.saved_notice").into_owned());
        cx.notify();
    }

    #[expect(
        clippy::too_many_lines,
        reason = "manual launch syncs the panel alias and registers lifecycle state"
    )]
    fn start_engine(&mut self, cx: &mut Context<Self>) {
        let exe_text = self.exe_input.read(cx).text().trim().to_owned();
        let args_text = self.args_input.read(cx).text().trim().to_owned();

        self.settings.basalt_exe_path = (!exe_text.is_empty()).then_some(exe_text.clone());
        self.settings.custom_launch_args.clone_from(&args_text);
        self.persist_settings();

        let build = if exe_text.is_empty() {
            self.telemetry.lock().discovered_exe.clone()
        } else {
            let candidate = PathBuf::from(&exe_text);
            if candidate.is_dir() {
                discover_basalt_build(&candidate, Some(&exe_text))
            } else {
                Some(EngineBuild {
                    engine_id: EngineId::Basalt,
                    executable: candidate,
                    version: None,
                })
            }
        };

        let Some(build) = build else {
            self.notice = Some(rust_i18n::t!("workbench.engine_not_found").into_owned());
            cx.notify();
            return;
        };

        let internal_port = self.settings.gateway_port.saturating_add(1);
        let active_preset_args = self.active_preset_args();
        let active_config = self.effective_config_path();
        let effective_manual = if !self.preset_editing
            && let Some(cfg_path) = active_config.as_deref()
        {
            match sync_config_before_launch(cfg_path, self.selected_model.as_deref(), &args_text) {
                Ok(cleaned) => cleaned,
                Err(err) => {
                    self.notice = Some(err);
                    cx.notify();
                    return;
                }
            }
        } else {
            args_text.clone()
        };
        let manual_model_path = self.selected_model.clone().or_else(|| {
            active_config
                .as_deref()
                .and_then(api_models::read_config_model_path)
        });
        let api_hash = manual_model_path
            .as_deref()
            .and_then(|path| self.api_runtime.hash_for_model_path(path));
        let api_alias = manual_model_path
            .as_deref()
            .and_then(|path| self.api_runtime.alias_for_model_path(path));
        // Launch only repairs indexing for models inside the persistent library; scanned-only
        // selections and plain config references must not re-enter the API index.
        if api_alias.is_none()
            && let Some(path) = &manual_model_path
            && self.is_in_library(path)
        {
            self.api_runtime.enqueue_index(vec![path.clone()]);
        }
        if let (Some(alias), Some(cfg)) = (api_alias.as_deref(), active_config.as_deref())
            && let Err(err) = api_models::write_alias_to_config(cfg, alias)
        {
            self.notice = Some(err);
            cx.notify();
            return;
        }
        let combined_args = if self.preset_editing {
            compose_launch_args(self.selected_model.as_deref(), &args_text)
        } else {
            compose_plan_a_launch_args(
                self.selected_model.as_deref(),
                active_config.as_deref(),
                active_preset_args.as_deref(),
                internal_port,
                &effective_manual,
            )
        };
        let spec = match build_raw_launch(&build, &combined_args, internal_port) {
            Ok(spec) => spec,
            Err(err) => {
                self.notice = Some(err.to_string());
                cx.notify();
                return;
            }
        };

        let label = api_alias.unwrap_or_else(|| {
            active_config
                .as_deref()
                .and_then(|cfg| std::fs::read_to_string(cfg).ok())
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                .and_then(|v| {
                    let first = v.get("models")?.get(0)?;
                    first
                        .get("alias")
                        .and_then(serde_json::Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .map(ToOwned::to_owned)
                        .or_else(|| {
                            first
                                .get("model")
                                .and_then(serde_json::Value::as_str)
                                .and_then(|m| std::path::Path::new(m).file_stem())
                                .and_then(std::ffi::OsStr::to_str)
                                .map(ToOwned::to_owned)
                        })
                })
                .or_else(|| {
                    self.selected_model
                        .as_ref()
                        .and_then(|p| p.file_stem())
                        .and_then(std::ffi::OsStr::to_str)
                        .map(ToOwned::to_owned)
                })
                .unwrap_or_else(|| "local-model".to_owned())
        });

        self.api_runtime
            .note_manual_start(&label, manual_model_path.as_deref(), api_hash);
        if let Err(err) = self.supervisor.start(label, &spec) {
            self.api_runtime.note_manual_start_failed();
            self.notice = Some(err.to_string());
        } else {
            self.notice = None;
            self.sync_gateway_metadata(cx);
        }
        self.last_status = self.supervisor.status();
        cx.notify();
    }

    fn effective_basalt_exe_path(&self, cx: &Context<Self>) -> Option<String> {
        let exe_text = self.exe_input.read(cx).text().trim().to_owned();
        if !exe_text.is_empty() {
            return Some(exe_text);
        }
        self.telemetry
            .lock()
            .discovered_exe
            .as_ref()
            .map(|b| b.executable.to_string_lossy().into_owned())
    }

    fn probe_python_env(&mut self, cx: &mut Context<Self>) {
        let Some(exe_str) = self.effective_basalt_exe_path(cx) else {
            self.python_env_report = Some(PythonEnvReport::NoRequirements);
            self.python_env_probing = false;
            return;
        };
        self.python_env_probing = true;
        let sink = Arc::clone(&self.pending_python_env_report);
        let path = PathBuf::from(exe_str);
        basalt_platform::spawn_thread("basalt-pyenv-probe", move || {
            let report = inspect_python_env(&path);
            *sink.lock() = Some(report);
        });
    }

    fn active_requirements_target(&self) -> Option<(PathBuf, PathBuf)> {
        match self.python_env_report.as_ref()? {
            PythonEnvReport::MissingVenv {
                root, requirements, ..
            }
            | PythonEnvReport::MissingPackages {
                root, requirements, ..
            } => Some((root.clone(), requirements.clone())),
            PythonEnvReport::NoRequirements | PythonEnvReport::Ready { .. } => None,
        }
    }

    fn trigger_install_python_deps(&mut self, cx: &mut Context<Self>) {
        if self.python_install_running {
            return;
        }
        let Some((root, requirements)) = self.active_requirements_target() else {
            return;
        };
        let bundled = basalt_platform::paths::bundled_uv_exe().ok();
        if let Some(uv) = resolve_uv(self.settings.uv_exe_path.as_deref(), bundled.as_deref()) {
            self.uv_download_confirm_open = false;
            self.spawn_python_install_with_uv(uv.path, root, requirements, cx);
        } else {
            self.uv_download_confirm_open = true;
            cx.notify();
        }
    }

    fn spawn_python_install_with_uv(
        &mut self,
        uv_exe: PathBuf,
        root: PathBuf,
        requirements: PathBuf,
        cx: &mut Context<Self>,
    ) {
        self.python_install_running = true;
        self.notice = Some(rust_i18n::t!("pyenv.installing").into_owned());
        let mirror = self.settings.pypi_mirror;
        let supervisor = self.supervisor.clone();
        let sink = Arc::clone(&self.pending_python_install_result);
        basalt_platform::spawn_thread("basalt-pyenv-install", move || {
            let mut log_fn = |line: String| supervisor.append_log(line);
            let res = install_with_uv(&uv_exe, &root, &requirements, mirror, &mut log_fn);
            *sink.lock() = Some(res);
        });
        cx.notify();
    }

    fn confirm_download_uv_and_install(&mut self, cx: &mut Context<Self>) {
        if self.python_install_running {
            return;
        }
        let Some((root, requirements)) = self.active_requirements_target() else {
            self.uv_download_confirm_open = false;
            cx.notify();
            return;
        };
        let Ok(dest_uv) = basalt_platform::paths::bundled_uv_exe() else {
            self.notice = Some("Unable to resolve data/tools/uv.exe path".to_owned());
            cx.notify();
            return;
        };
        self.uv_download_confirm_open = false;
        self.python_install_running = true;
        self.notice = Some(rust_i18n::t!("pyenv.installing").into_owned());
        let mirror = self.settings.pypi_mirror;
        let gh_mirror_prefix = self.settings.github_mirror_prefix();
        let supervisor = self.supervisor.clone();
        let sink = Arc::clone(&self.pending_python_install_result);
        basalt_platform::spawn_thread("basalt-uv-download-install", move || {
            let mut log_fn = |line: String| supervisor.append_log(line);
            let res = download_uv_binary(&dest_uv, gh_mirror_prefix.as_deref(), &mut log_fn)
                .and_then(|uv_path| {
                    install_with_uv(&uv_path, &root, &requirements, mirror, &mut log_fn)
                });
            *sink.lock() = Some(res);
        });
        cx.notify();
    }

    fn confirm_install_with_pip(&mut self, cx: &mut Context<Self>) {
        if self.python_install_running {
            return;
        }
        let Some((root, requirements)) = self.active_requirements_target() else {
            self.uv_download_confirm_open = false;
            cx.notify();
            return;
        };
        self.uv_download_confirm_open = false;
        self.python_install_running = true;
        self.notice = Some(rust_i18n::t!("pyenv.installing").into_owned());
        let mirror = self.settings.pypi_mirror;
        let supervisor = self.supervisor.clone();
        let sink = Arc::clone(&self.pending_python_install_result);
        basalt_platform::spawn_thread("basalt-pip-install", move || {
            let mut log_fn = |line: String| supervisor.append_log(line);
            let res = install_with_system_pip(&root, &requirements, mirror, &mut log_fn);
            *sink.lock() = Some(res);
        });
        cx.notify();
    }

    fn pick_uv_exe(&self, cx: &mut Context<Self>) {
        let current = self.uv_path_input.read(cx).text().trim().to_owned();
        let initial_dir = if current.is_empty() {
            basalt_platform::paths::tools_dir().ok()
        } else {
            let path = PathBuf::from(current);
            if path.is_dir() {
                Some(path)
            } else {
                path.parent().map(std::path::Path::to_path_buf)
            }
        };
        let sink = Arc::clone(&self.pending_uv_exe);
        let title = rust_i18n::t!("settings.uv_pick_file").into_owned();
        spawn_pick_uv_exe(title, initial_dir, move |picked| {
            if let Some(file) = picked {
                *sink.lock() = Some(file);
            }
        });
    }

    fn save_uv_path(&mut self, cx: &mut Context<Self>) {
        let raw = self.uv_path_input.read(cx).text().trim().to_owned();
        self.settings.uv_exe_path = (!raw.is_empty()).then_some(raw);
        self.persist_settings();
        self.settings_notice = Some(rust_i18n::t!("settings.uv_saved").into_owned());
        cx.notify();
    }

    fn set_pypi_mirror(&mut self, mirror: PypiMirror, cx: &mut Context<Self>) {
        self.settings.pypi_mirror = mirror;
        self.persist_settings();
        cx.notify();
    }

    fn set_startup_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        match set_launch_at_startup(enabled) {
            Ok(()) => {
                self.settings.launch_at_startup = enabled;
                self.persist_settings();
                self.settings_notice = None;
            }
            Err(err) => {
                self.settings_notice = Some(err);
            }
        }
        cx.notify();
    }

    fn set_close_to_tray(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.minimize_to_tray_on_close = enabled;
        self.close_to_tray_flag.store(enabled, Ordering::Relaxed);
        self.persist_settings();
        cx.notify();
    }

    #[expect(
        clippy::too_many_lines,
        reason = "renders Python env status bar and optional uv download confirmation prompt"
    )]
    fn render_python_env_bar(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let report = self.python_env_report.as_ref()?;
        if !self.python_install_running
            && !self.uv_download_confirm_open
            && matches!(
                report,
                PythonEnvReport::NoRequirements | PythonEnvReport::Ready { .. }
            )
        {
            return None;
        }

        let mut row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(theme::s_8())
            .px(theme::s_12())
            .py(theme::s_6())
            .bg(theme::wash())
            .border(theme::border_1())
            .border_color(theme::line())
            .rounded(theme::r_8());

        let status_el = if self.python_install_running {
            theme::type_caption(div())
                .text_color(theme::signal())
                .child(rust_i18n::t!("pyenv.installing").into_owned())
        } else if self.python_env_probing {
            theme::type_caption(div()).child(rust_i18n::t!("pyenv.checking").into_owned())
        } else {
            match report {
                PythonEnvReport::Ready { .. } => theme::type_caption(div())
                    .text_color(theme::synced())
                    .child(rust_i18n::t!("pyenv.ready").into_owned()),
                PythonEnvReport::MissingVenv { package_count, .. } => theme::type_caption(div())
                    .text_color(theme::signal())
                    .child(format!(
                        "{} ({package_count})",
                        rust_i18n::t!("pyenv.missing_venv")
                    )),
                PythonEnvReport::MissingPackages { missing, .. } => theme::type_caption(div())
                    .text_color(theme::signal())
                    .child(format!(
                        "{}: {}",
                        rust_i18n::t!("pyenv.missing_pkgs"),
                        missing.join(", ")
                    )),
                PythonEnvReport::NoRequirements => theme::type_caption(div()),
            }
        };

        let needs_install = matches!(
            report,
            PythonEnvReport::MissingVenv { .. } | PythonEnvReport::MissingPackages { .. }
        );

        let mut actions = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_shrink_0()
            .gap(theme::s_6());

        if needs_install {
            actions = actions.child(
                Button::new(
                    "btn-install-pyenv",
                    rust_i18n::t!("pyenv.install_action").into_owned(),
                )
                .variant(ButtonVariant::Primary)
                .size(ButtonSize::Small)
                .disabled(self.python_install_running)
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.trigger_install_python_deps(cx);
                })),
            );
        }

        actions = actions.child(
            Button::new(
                "btn-recheck-pyenv",
                rust_i18n::t!("pyenv.recheck_action").into_owned(),
            )
            .variant(ButtonVariant::Standard)
            .size(ButtonSize::Small)
            .disabled(self.python_install_running || self.python_env_probing)
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.probe_python_env(cx);
                cx.notify();
            })),
        );

        row = row.child(status_el).child(actions);

        let mut block = div().flex().flex_col().gap(theme::s_6()).child(row);

        if self.uv_download_confirm_open {
            block = block.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_8())
                    .p(theme::s_12())
                    .bg(theme::surface())
                    .border(theme::border_1())
                    .border_color(theme::signal_line())
                    .rounded(theme::r_8())
                    .child(
                        theme::type_dense(div())
                            .child(rust_i18n::t!("pyenv.confirm_uv_title").into_owned()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(theme::s_8())
                            .child(
                                Button::new(
                                    "btn-confirm-dl-uv",
                                    rust_i18n::t!("pyenv.confirm_download_uv").into_owned(),
                                )
                                .variant(ButtonVariant::Primary)
                                .size(ButtonSize::Small)
                                .on_click(cx.listener(
                                    |this, _event, _window, cx| {
                                        this.confirm_download_uv_and_install(cx);
                                    },
                                )),
                            )
                            .child(
                                Button::new(
                                    "btn-confirm-use-pip",
                                    rust_i18n::t!("pyenv.confirm_use_pip").into_owned(),
                                )
                                .variant(ButtonVariant::Standard)
                                .size(ButtonSize::Small)
                                .on_click(cx.listener(
                                    |this, _event, _window, cx| {
                                        this.confirm_install_with_pip(cx);
                                    },
                                )),
                            )
                            .child(
                                Button::new(
                                    "btn-confirm-cancel-uv",
                                    rust_i18n::t!("preset.cancel_action").into_owned(),
                                )
                                .variant(ButtonVariant::Subtle)
                                .size(ButtonSize::Small)
                                .on_click(cx.listener(
                                    |this, _event, _window, cx| {
                                        this.uv_download_confirm_open = false;
                                        cx.notify();
                                    },
                                )),
                            ),
                    ),
            );
        }

        Some(block)
    }

    fn stop_engine(&mut self, cx: &mut Context<Self>) {
        self.supervisor.stop();
        self.api_runtime.note_stopped();
        self.last_status = self.supervisor.status();
        self.notice = None;
        cx.notify();
    }

    /// Detaches from the running engine (keeping model weights loaded), releases the local
    /// gateway port, launches the fresh `basalt-ui.exe` sibling, and exits this UI process.
    fn seamless_restart_ui(&mut self, cx: &mut Context<Self>) {
        let Some(target_exe) = resolve_relaunch_exe() else {
            self.notice = Some(rust_i18n::t!("workbench.seamless_restart_failed").into_owned());
            cx.notify();
            return;
        };
        self.handoff_exit.store(true, Ordering::Relaxed);
        self.force_quit_flag.store(true, Ordering::Relaxed);
        self.supervisor.detach();
        self.gateway = None;

        if let Err(err) = spawn_detached_exe(&target_exe) {
            self.handoff_exit.store(false, Ordering::Relaxed);
            self.notice = Some(format!(
                "{}: {err}",
                rust_i18n::t!("workbench.seamless_restart_failed")
            ));
            cx.notify();
            return;
        }
        cx.quit();
    }

    fn pick_exe_folder(&self, cx: &mut Context<Self>) {
        let current = self.exe_input.read(cx).text().trim().to_owned();
        let initial_dir = if current.is_empty() {
            basalt_platform::paths::engines_dir().ok()
        } else {
            let path = PathBuf::from(current);
            if path.is_dir() {
                Some(path)
            } else {
                path.parent().map(std::path::Path::to_path_buf)
            }
        };
        let sink = Arc::clone(&self.pending_exe_folder);
        let title = rust_i18n::t!("launcher.pick_folder").into_owned();
        spawn_pick_folder(title, initial_dir, move |picked| {
            if let Some(dir) = picked {
                *sink.lock() = Some(dir);
            }
        });
    }

    fn pick_models_folder(&self, cx: &mut Context<Self>) {
        let current = self.models_dir_input.read(cx).text().trim().to_owned();
        let initial_dir = if current.is_empty() {
            basalt_platform::paths::models_dir().ok()
        } else {
            let path = PathBuf::from(current);
            path.is_dir().then_some(path)
        };
        let sink = Arc::clone(&self.pending_models_folder);
        let title = rust_i18n::t!("models.pick_folder").into_owned();
        spawn_pick_folder(title, initial_dir, move |picked| {
            if let Some(dir) = picked {
                *sink.lock() = Some(dir);
            }
        });
    }

    fn pick_import_model(&self, cx: &mut Context<Self>) {
        let current = self.models_dir_input.read(cx).text().trim().to_owned();
        let initial_dir = if current.is_empty() {
            basalt_platform::paths::models_dir().ok()
        } else {
            let path = PathBuf::from(current);
            if path.is_dir() {
                Some(path)
            } else {
                path.parent().map(std::path::Path::to_path_buf)
            }
        };
        let sink = Arc::clone(&self.pending_import_model);
        let title = rust_i18n::t!("models.import_action").into_owned();
        spawn_pick_model_file(title, initial_dir, move |picked| {
            if let Some(p) = picked {
                *sink.lock() = Some(p);
            }
        });
        cx.notify();
    }

    fn select_model_path(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.selected_model = Some(path.clone());
        self.selected_model_group = path.parent().map(|p| p.to_string_lossy().into_owned());
        self.preset_menu_open = false;
        self.preset_naming = None;
        self.preset_editing = false;
        self.confirm_delete_preset = None;

        self.active_preset_name = self.presets.default_preset_name(&path).map(str::to_owned);
        self.active_config_path = self.effective_config_path();
        self.config_editor.update(cx, ConfigEditorPane::close);
        // Keep the manual extra-args box clean; the selected preset is reflected directly in
        // the auto-filled default launch command strip above.
        self.args_input.update(cx, |input, cx| {
            input.set_text(String::new(), cx);
        });

        self.notice = Some(rust_i18n::t!("models.selected_notice").into_owned());
        self.sync_config_studio_context(cx);
        cx.notify();
    }

    /// Pushes a read-only snapshot of model/preset/hardware facts into the Config Studio
    /// so it can render its scope, chain card, and VRAM estimate without reaching back
    /// into the shell.
    fn sync_config_studio_context(&mut self, cx: &mut Context<Self>) {
        let library = self.library_model_entries();
        let model = self
            .selected_model
            .clone()
            .or_else(|| library.first().map(|m| m.path.clone()));
        let (model_name, model_size_bytes) = model.as_deref().map_or_else(
            || (String::new(), 0u64),
            |path| {
                library.iter().find(|m| m.path == path).map_or_else(
                    || {
                        (
                            path.file_name()
                                .map_or_default(|n| n.to_string_lossy().into_owned()),
                            0u64,
                        )
                    },
                    |m| (m.name.clone(), m.size_bytes),
                )
            },
        );
        let presets = model.as_deref().map(|model| {
            let list = self.presets.presets_for_model(model);
            let default = self.presets.default_preset(model);
            PresetSummary {
                count: list.len(),
                names: list.iter().map(|p| p.name.clone()).collect(),
                default_name: default.map(|p| p.name.clone()),
                default_config_path: default
                    .and_then(|p| p.config_path.as_deref().map(PathBuf::from)),
            }
        });
        let hardware = self.telemetry.lock().clone();
        let hw = &hardware.hardware;
        let context = StudioContext {
            page_active: self.page == Page::Config,
            model_path: model,
            model_name,
            model_size_bytes,
            presets: presets.unwrap_or_default(),
            effective_config_path: self.effective_config_path(),
            configs_dir: basalt_platform::paths::configs_dir().ok(),
            free_vram_mib: hw.gpus.first().map_or(0, |g| g.free_vram_mib),
            available_ram_mib: hw.available_ram_mib,
        };
        self.config_studio.update(cx, |studio, cx| {
            studio.set_context(context, cx);
        });
    }

    /// Opens the Config Studio, optionally scoping it to `model_path` and starting the
    /// new-config modal. Used by the Models workspace inspector to jump into config editing.
    pub(crate) fn open_config_studio(
        &mut self,
        model_path: Option<PathBuf>,
        new_config: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(path) = model_path {
            self.select_model_path(path, cx);
        }
        self.page = Page::Config;
        self.sync_config_studio_context(cx);
        if new_config {
            self.config_studio
                .update(cx, ConfigStudio::begin_new_config);
        }
        cx.notify();
    }

    fn effective_config_path(&self) -> Option<PathBuf> {
        if let (Some(model), Some(name)) = (
            self.selected_model.as_deref(),
            self.active_preset_name.as_deref(),
        ) && let Some(preset) = self.presets.find_preset(model, name)
            && let Some(cfg) = preset.config_path.as_deref()
        {
            return Some(PathBuf::from(cfg));
        }
        self.active_config_path.clone()
    }

    fn pick_config_file(&self) {
        let initial_dir = self
            .effective_config_path()
            .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
            .or_else(|| basalt_platform::paths::configs_dir().ok());
        let sink = Arc::clone(&self.pending_config_file);
        let title = rust_i18n::t!("preset.pick_config").into_owned();
        spawn_pick_config_file(title, initial_dir, move |picked| {
            if let Some(file) = picked {
                *sink.lock() = Some(file);
            }
        });
    }

    fn bind_config_path(&mut self, cfg_path: Option<PathBuf>, cx: &mut Context<Self>) {
        self.active_config_path.clone_from(&cfg_path);
        if let (Some(model), Some(preset_name)) =
            (self.selected_model.clone(), self.active_preset_name.clone())
        {
            let as_str = cfg_path
                .as_deref()
                .map(|p| p.to_string_lossy().into_owned());
            let _ = self
                .presets
                .set_preset_config_path(&model, &preset_name, as_str.as_deref());
            self.persist_presets();
        }
        if let Some(path) = cfg_path {
            self.notice = Some(format!(
                "{}: {}",
                rust_i18n::t!("preset.config_bound_notice"),
                path.display()
            ));
        } else {
            self.config_editor.update(cx, ConfigEditorPane::close);
        }
        cx.notify();
    }

    fn build_preset_config_path(&self, name: &str) -> Option<PathBuf> {
        let configs_dir = basalt_platform::paths::configs_dir().ok()?;
        let sanitize = |raw: &str| -> String {
            raw.chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect()
        };
        let parent_tag = self
            .selected_model
            .as_deref()
            .and_then(|p| p.parent())
            .and_then(|p| p.file_name())
            .and_then(std::ffi::OsStr::to_str)
            .map(sanitize)
            .filter(|s| !s.is_empty());
        let stem = sanitize(name);
        let stem = if stem.is_empty() {
            "basalt".to_owned()
        } else {
            stem
        };
        let file_name = match parent_tag {
            Some(dir) => format!("{dir}__{stem}.config.json"),
            None => format!("{stem}.config.json"),
        };
        Some(configs_dir.join(file_name))
    }

    /// Merges the current config (if any) + manual CLI overrides into a standalone Basalt v2 JSON
    /// config at `dest_path`, returning any CLI-only flags that could not be stored in JSON.
    fn materialize_hybrid_config(
        &self,
        dest_path: &std::path::Path,
        cli_args: &str,
    ) -> Result<String, String> {
        let mut cfg = match self.effective_config_path() {
            Some(src) if src.is_file() => EditableBasaltConfig::load_from_path(&src)?,
            _ => EditableBasaltConfig::default_for_model(self.selected_model.as_deref()),
        };
        if let Some(model) = self.selected_model.as_deref() {
            cfg.set_model_path(model);
        }
        let remaining = cfg.merge_cli_args(cli_args)?;
        cfg.save_to_path(dest_path)?;
        Ok(join_cli_tokens(&remaining))
    }

    fn create_and_edit_config(&mut self, cx: &mut Context<Self>) {
        let stem = self
            .active_preset_name
            .as_deref()
            .or_else(|| {
                self.selected_model
                    .as_deref()
                    .and_then(|p| p.file_stem())
                    .and_then(std::ffi::OsStr::to_str)
            })
            .unwrap_or("basalt")
            .to_owned();
        let Some(file_path) = self.build_preset_config_path(&stem) else {
            return;
        };
        self.bind_config_path(Some(file_path.clone()), cx);
        let selected_model = self.selected_model.clone();
        self.config_editor.update(cx, |editor, cx| {
            editor.open_file(file_path, selected_model.as_deref(), cx);
        });
        cx.notify();
    }

    fn toggle_config_editor(&mut self, cx: &mut Context<Self>) {
        let is_open = self.config_editor.read(cx).is_open();
        if is_open {
            self.config_editor.update(cx, ConfigEditorPane::close);
        } else if let Some(path) = self.effective_config_path() {
            let selected_model = self.selected_model.clone();
            self.config_editor.update(cx, |editor, cx| {
                editor.open_file(path, selected_model.as_deref(), cx);
            });
        }
        cx.notify();
    }

    fn active_preset_args(&self) -> Option<String> {
        let model = self.selected_model.as_deref()?;
        let name = self.active_preset_name.as_deref()?;
        self.presets
            .find_preset(model, name)
            .map(|preset| preset.extra_args.clone())
    }

    fn persist_presets(&self) {
        if let Some(path) = &self.presets_path
            && let Err(err) = self.presets.save_to_path(path)
        {
            log::warn!("failed to save presets to {}: {err}", path.display());
        }
    }

    fn is_preset_dirty(&self, cx: &Context<Self>) -> bool {
        if self.selected_model.is_none() {
            return false;
        }
        let current = self.args_input.read(cx).text().trim();
        if self.preset_editing {
            let baseline = self.active_preset_args();
            current != baseline.as_deref().map_or("", str::trim)
        } else {
            !current.is_empty()
        }
    }

    fn apply_preset(&mut self, preset_name: Option<String>, cx: &mut Context<Self>) {
        let Some(model) = self.selected_model.clone() else {
            return;
        };
        self.preset_menu_open = false;
        self.preset_naming = None;
        self.preset_editing = false;
        self.confirm_delete_preset = None;

        match preset_name {
            None => {
                self.active_preset_name = None;
                self.active_config_path = None;
            }
            Some(name) => {
                if let Some(preset) = self.presets.find_preset(&model, &name) {
                    self.active_preset_name = Some(preset.name.clone());
                    self.active_config_path = preset.config_path.as_deref().map(PathBuf::from);
                }
            }
        }
        self.config_editor.update(cx, ConfigEditorPane::close);
        self.args_input.update(cx, |input, cx| {
            input.set_text(String::new(), cx);
        });
        cx.notify();
    }

    fn begin_edit_preset(&mut self, cx: &mut Context<Self>) {
        let Some(existing_args) = self.active_preset_args() else {
            return;
        };
        self.preset_menu_open = false;
        self.preset_naming = None;
        self.confirm_delete_preset = None;
        self.preset_editing = true;
        self.args_input.update(cx, |input, cx| {
            input.set_text(existing_args, cx);
        });
        cx.notify();
    }

    fn cancel_edit_preset(&mut self, cx: &mut Context<Self>) {
        self.preset_editing = false;
        self.args_input.update(cx, |input, cx| {
            input.set_text(String::new(), cx);
        });
        cx.notify();
    }

    fn update_active_preset(&mut self, cx: &mut Context<Self>) {
        let (Some(model), Some(active)) =
            (self.selected_model.clone(), self.active_preset_name.clone())
        else {
            return;
        };
        let manual = self.args_input.read(cx).text().trim().to_owned();
        let existing = self.active_preset_args();
        let merged = merge_preset_args(existing.as_deref(), &manual, self.preset_editing);

        let dest_cfg = self
            .effective_config_path()
            .or_else(|| self.build_preset_config_path(&active));
        let (final_extra, final_cfg) = if let Some(cfg_path) = dest_cfg {
            match self.materialize_hybrid_config(&cfg_path, &merged) {
                Ok(leftover) => (leftover, Some(cfg_path)),
                Err(err) => {
                    self.notice = Some(err);
                    cx.notify();
                    return;
                }
            }
        } else {
            (merged, None)
        };

        match self.presets.save_preset(&model, &active, &final_extra) {
            Ok(canonical) => {
                if let Some(cfg_path) = final_cfg {
                    let cfg_str = cfg_path.to_string_lossy().into_owned();
                    let _ = self
                        .presets
                        .set_preset_config_path(&model, &canonical, Some(&cfg_str));
                    self.active_config_path = Some(cfg_path.clone());
                    if self.config_editor.read(cx).is_open() {
                        let sel = self.selected_model.clone();
                        self.config_editor.update(cx, |editor, cx| {
                            editor.open_file(cfg_path, sel.as_deref(), cx);
                        });
                    }
                }
                self.active_preset_name = Some(canonical);
                self.preset_editing = false;
                self.args_input.update(cx, |input, cx| {
                    input.set_text(String::new(), cx);
                });
                self.persist_presets();
                self.notice = Some(rust_i18n::t!("preset.saved_notice").into_owned());
            }
            Err(err) => {
                self.notice = Some(err.to_string());
            }
        }
        cx.notify();
    }

    fn begin_new_preset(&mut self, cx: &mut Context<Self>) {
        if self.selected_model.is_none() {
            return;
        }
        self.preset_menu_open = false;
        self.confirm_delete_preset = None;
        self.preset_naming = Some(PresetNaming::New);
        self.preset_name_input.update(cx, |input, cx| {
            input.set_text(String::new(), cx);
        });
        cx.notify();
    }

    fn begin_rename_preset(&mut self, target: String, cx: &mut Context<Self>) {
        self.preset_menu_open = false;
        self.confirm_delete_preset = None;
        self.preset_naming = Some(PresetNaming::Rename {
            target: target.clone(),
        });
        self.preset_name_input.update(cx, |input, cx| {
            input.set_text(target, cx);
        });
        cx.notify();
    }

    fn cancel_preset_naming(&mut self, cx: &mut Context<Self>) {
        self.preset_naming = None;
        cx.notify();
    }

    fn submit_preset_naming(&mut self, cx: &mut Context<Self>) {
        let (Some(model), Some(mode)) = (self.selected_model.clone(), self.preset_naming.clone())
        else {
            return;
        };
        let raw_name = self.preset_name_input.read(cx).text().trim().to_owned();
        match mode {
            PresetNaming::New => {
                let manual = self.args_input.read(cx).text().trim().to_owned();
                let existing = self.active_preset_args();
                let merged = merge_preset_args(existing.as_deref(), &manual, self.preset_editing);
                let new_cfg_path = self.build_preset_config_path(&raw_name);
                let (final_extra, final_cfg) = if let Some(cfg_path) = new_cfg_path {
                    match self.materialize_hybrid_config(&cfg_path, &merged) {
                        Ok(leftover) => (leftover, Some(cfg_path)),
                        Err(err) => {
                            self.notice = Some(err);
                            cx.notify();
                            return;
                        }
                    }
                } else {
                    (merged, self.effective_config_path())
                };
                match self.presets.save_preset(&model, &raw_name, &final_extra) {
                    Ok(canonical) => {
                        if let Some(cfg) = final_cfg {
                            let cfg_str = cfg.to_string_lossy().into_owned();
                            let _ = self.presets.set_preset_config_path(
                                &model,
                                &canonical,
                                Some(&cfg_str),
                            );
                            self.active_config_path = Some(cfg);
                        }
                        if self.presets.default_preset_name(&model).is_none() {
                            let _ = self.presets.set_model_default(&model, Some(&canonical));
                        }
                        self.active_preset_name = Some(canonical);
                        self.preset_naming = None;
                        self.preset_editing = false;
                        self.args_input.update(cx, |input, cx| {
                            input.set_text(String::new(), cx);
                        });
                        self.persist_presets();
                        self.notice = Some(rust_i18n::t!("preset.saved_notice").into_owned());
                    }
                    Err(err) => {
                        self.notice = Some(err.to_string());
                    }
                }
            }
            PresetNaming::Rename { target } => {
                match self.presets.rename_preset(&model, &target, &raw_name) {
                    Ok(new_name) => {
                        if self
                            .active_preset_name
                            .as_deref()
                            .is_some_and(|active| active.eq_ignore_ascii_case(&target))
                        {
                            self.active_preset_name = Some(new_name);
                        }
                        self.preset_naming = None;
                        self.persist_presets();
                        self.notice = Some(rust_i18n::t!("preset.renamed_notice").into_owned());
                    }
                    Err(err) => {
                        self.notice = Some(err.to_string());
                    }
                }
            }
        }
        cx.notify();
    }

    fn duplicate_preset(&mut self, source_name: String, cx: &mut Context<Self>) {
        let Some(model) = self.selected_model.clone() else {
            return;
        };
        match self.presets.duplicate_preset(&model, &source_name) {
            Ok(new_name) => {
                // Give the duplicated preset its own independent copy of the config JSON so
                // editing the duplicate never mutates the original preset's config file.
                let source_cfg = self
                    .presets
                    .find_preset(&model, &new_name)
                    .and_then(|p| p.config_path.clone());
                if let Some(src_str) = source_cfg {
                    let src_path = PathBuf::from(&src_str);
                    if src_path.is_file()
                        && let Some(cloned_path) = self.build_preset_config_path(&new_name)
                    {
                        if let Some(parent) = cloned_path.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        if std::fs::copy(&src_path, &cloned_path).is_ok() {
                            let cloned_str = cloned_path.to_string_lossy().into_owned();
                            let _ = self.presets.set_preset_config_path(
                                &model,
                                &new_name,
                                Some(&cloned_str),
                            );
                            self.active_config_path = Some(cloned_path);
                        }
                    }
                }
                self.active_preset_name = Some(new_name);
                self.preset_menu_open = false;
                self.preset_editing = false;
                self.confirm_delete_preset = None;
                self.args_input.update(cx, |input, cx| {
                    input.set_text(String::new(), cx);
                });
                self.persist_presets();
                self.notice = Some(rust_i18n::t!("preset.duplicated_notice").into_owned());
            }
            Err(err) => {
                self.notice = Some(err.to_string());
            }
        }
        cx.notify();
    }

    fn delete_preset_step(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(model) = self.selected_model.clone() else {
            return;
        };
        let confirmed = self
            .confirm_delete_preset
            .as_deref()
            .is_some_and(|pending| pending.eq_ignore_ascii_case(&name));
        if !confirmed {
            self.confirm_delete_preset = Some(name);
            cx.notify();
            return;
        }
        self.confirm_delete_preset = None;
        if self.presets.delete_preset(&model, &name) {
            if self
                .active_preset_name
                .as_deref()
                .is_some_and(|active| active.eq_ignore_ascii_case(&name))
            {
                self.active_preset_name = None;
                self.args_input.update(cx, |input, cx| {
                    input.set_text(String::new(), cx);
                });
            }
            self.persist_presets();
            self.notice = Some(rust_i18n::t!("preset.deleted_notice").into_owned());
        }
        cx.notify();
    }

    fn toggle_default_preset(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(model) = self.selected_model.clone() else {
            return;
        };
        let is_currently_default = self
            .presets
            .default_preset_name(&model)
            .is_some_and(|current| current.eq_ignore_ascii_case(&name));
        let next = if is_currently_default {
            None
        } else {
            Some(name.as_str())
        };
        match self.presets.set_model_default(&model, next) {
            Ok(()) => {
                self.persist_presets();
                self.notice = Some(rust_i18n::t!("preset.default_updated_notice").into_owned());
            }
            Err(err) => {
                self.notice = Some(err.to_string());
            }
        }
        cx.notify();
    }

    /// Case-insensitive membership test against the persisted model library.
    fn is_in_library(&self, path: &std::path::Path) -> bool {
        let candidate = path.to_string_lossy();
        self.settings
            .library_models
            .iter()
            .any(|entry| entry.eq_ignore_ascii_case(&candidate))
    }

    /// Appends a scanned model to the persistent "Added Model Library".
    fn add_model_to_library(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.api_runtime.enqueue_index(vec![path.clone()]);
        if self.is_in_library(&path) {
            return;
        }
        self.settings
            .library_models
            .push(path.to_string_lossy().into_owned());
        self.persist_settings();
        cx.notify();
    }

    /// Adds every currently scanned model that is not already in the library.
    fn add_all_scanned_models(&mut self, cx: &mut Context<Self>) {
        let scanned = self.telemetry.lock().models.clone();
        self.api_runtime
            .enqueue_index(scanned.iter().map(|m| m.path.clone()).collect());
        let mut added = 0usize;
        for model in scanned {
            if !self.is_in_library(&model.path) {
                self.settings
                    .library_models
                    .push(model.path.to_string_lossy().into_owned());
                added += 1;
            }
        }
        if added > 0 {
            self.persist_settings();
        }
        cx.notify();
    }

    /// Drops a single entry from the persistent model library and prunes its API model
    /// state so the gateway stops exposing it.
    fn remove_model_from_library(&mut self, target: &str, cx: &mut Context<Self>) {
        self.settings
            .library_models
            .retain(|entry| !entry.eq_ignore_ascii_case(target));
        self.settings
            .pinned_models
            .retain(|entry| !entry.eq_ignore_ascii_case(target));
        if self
            .models_workspace_selected
            .as_deref()
            .is_some_and(|path| path.to_string_lossy().eq_ignore_ascii_case(target))
        {
            self.models_workspace_selected = None;
        }
        self.persist_settings();
        self.api_runtime
            .remove_library_model(std::path::Path::new(target));
        cx.notify();
    }

    /// Materializes the persisted library strings into renderable model entries.
    fn library_model_entries(&self) -> Vec<LocalModel> {
        self.settings
            .library_models
            .iter()
            .map(|entry| {
                let path = PathBuf::from(entry);
                let name = path
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .filter(|stem| !stem.trim().is_empty())
                    .unwrap_or_else(|| "unnamed".to_owned());
                let size_bytes = std::fs::metadata(&path).map_or(0, |meta| meta.len());
                LocalModel {
                    name,
                    path,
                    size_bytes,
                }
            })
            .collect()
    }

    fn rescan_models(&mut self, cx: &mut Context<Self>) {
        let models_dir_text = self.models_dir_input.read(cx).text().trim().to_owned();
        self.settings.models_dir = (!models_dir_text.is_empty()).then_some(models_dir_text.clone());
        self.persist_settings();

        // Keep the online hub's download target in sync with the configured models folder.
        let hub_target = if models_dir_text.is_empty() {
            basalt_platform::paths::models_dir().unwrap_or_else(|_| PathBuf::from("data/models"))
        } else {
            PathBuf::from(&models_dir_text)
        };
        *self.hub_target_dir.lock() = hub_target;

        let telemetry = Arc::clone(&self.telemetry);
        let explicit_exe = self.settings.basalt_exe_path.clone();
        let explicit_models_dir = self.settings.models_dir.clone();
        basalt_platform::spawn_thread("basalt-rescan", move || {
            let engines_dir = basalt_platform::paths::engines_dir().ok();
            let models_dir = explicit_models_dir
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
                .or_else(|| basalt_platform::paths::models_dir().ok());
            let discovered_exe = engines_dir
                .as_deref()
                .and_then(|dir| discover_basalt_build(dir, explicit_exe.as_deref()));
            let models = models_dir.as_deref().map_or_default(discover_local_models);
            let mut guard = telemetry.lock();
            guard.discovered_exe = discovered_exe;
            guard.models = models;
            guard.generation = guard.generation.wrapping_add(1);
        });
        cx.notify();
    }

    fn set_theme(&mut self, mode: ThemeMode, cx: &mut Context<Self>) {
        if self.settings.theme == mode {
            return;
        }
        self.settings.theme = mode;
        theme::set_theme_mode(mode);
        self.persist_settings();
        cx.notify();
    }

    fn set_language(&mut self, language: Language, cx: &mut Context<Self>) {
        if self.settings.language == language {
            return;
        }
        self.settings.language = language;
        rust_i18n::set_locale(language.as_locale());
        self.persist_settings();
        cx.notify();
    }

    /// Mirrors the Monitor request-table column selection into persisted settings.
    pub(crate) fn persist_monitor_columns(&mut self) {
        self.settings.monitor_visible_columns = self.monitor.col_visible.to_vec();
        self.persist_settings();
    }

    fn persist_settings(&self) {
        let Some(path) = self.settings_path.as_ref() else {
            return;
        };
        let path = path.clone();
        let settings = self.settings.clone();
        basalt_platform::spawn_thread("save-settings", move || {
            if let Err(err) = settings.save_to_path(&path) {
                log::warn!("failed to persist settings to {}: {err}", path.display());
            }
        });
    }

    /// Re-points the built-in chat pane at the current gateway endpoint + first enabled key.
    fn update_chat_pane(&mut self, cx: &mut Context<Self>) {
        let endpoint = self.settings.gateway_endpoint();
        let first_key = self.settings.enabled_api_keys().into_iter().next();
        self.chat_pane.update(cx, |pane, cx| {
            pane.set_endpoint_and_key(endpoint, first_key, cx);
        });
    }

    /// Returns the preferred user-facing gateway base URL (`192.168.x.x` in LAN `0.0.0.0` mode,
    /// `127.0.0.1` in local mode).
    fn preferred_display_endpoint(&self) -> String {
        let host = preferred_display_host(&self.settings.gateway_host, &self.local_ipv4s);
        format!("http://{host}:{}/v1", self.settings.gateway_port)
    }

    /// Fills the gateway bind-host field with one of the quick presets and applies immediately.
    fn set_gateway_host_preset(&mut self, host: &str, cx: &mut Context<Self>) {
        let host = host.to_owned();
        self.gateway_host_input
            .update(cx, |input, cx| input.set_text(host, cx));
        self.apply_gateway_settings(cx);
    }

    /// Validates the bind host/port fields, restarts the gateway, and re-points the chat pane.
    fn apply_gateway_settings(&mut self, cx: &mut Context<Self>) {
        let host = self.gateway_host_input.read(cx).text().trim().to_owned();
        let port_text = self.gateway_port_input.read(cx).text().trim().to_owned();

        let port = match port_text.parse::<u16>() {
            Ok(value) if value > 0 => value,
            _ => {
                self.settings_notice =
                    Some(rust_i18n::t!("settings.gateway_invalid_port").into_owned());
                cx.notify();
                return;
            }
        };

        let host_valid = host == "localhost" || IpAddr::from_str(&host).is_ok();
        if !host_valid {
            self.settings_notice =
                Some(rust_i18n::t!("settings.gateway_invalid_host").into_owned());
            cx.notify();
            return;
        }

        // Preserve the live upstream binding across the restart so a running engine keeps
        // receiving traffic on the new socket.
        let preserved_upstream = self.gateway.as_ref().and_then(GatewayHandle::upstream);
        if let Some(mut old) = self.gateway.take() {
            old.shutdown();
        }

        let model_host: Arc<dyn basalt_gateway::ModelHost> = Arc::new(self.api_runtime.clone());
        match start_gateway_on_with_host(
            &host,
            port,
            self.settings.enabled_api_keys(),
            Some(model_host),
        ) {
            Ok(gw) => {
                if let Some(target) = preserved_upstream {
                    gw.set_upstream(Some(target));
                }
                if let Ok(data_dir) = basalt_platform::paths::data_dir() {
                    gw.set_telemetry_log_path(data_dir.join("logs").join("gateway-requests.jsonl"));
                }
                self.gateway = Some(gw);
                self.settings.gateway_host = host;
                self.settings.gateway_port = port;
                self.local_ipv4s = local_ipv4_addresses();
                self.monitor.selected_url_idx = 0;
                self.gateway_host_input.update(cx, |input, cx| {
                    input.set_text(self.settings.gateway_host.clone(), cx);
                });
                self.gateway_port_input.update(cx, |input, cx| {
                    input.set_text(self.settings.gateway_port.to_string(), cx);
                });
                self.sync_gateway_metadata(cx);
                self.persist_settings();
                self.update_chat_pane(cx);
                let display_ep = self.preferred_display_endpoint();
                self.settings_notice = Some(format!(
                    "{} {display_ep}",
                    rust_i18n::t!("settings.gateway_applied"),
                ));
            }
            Err(err) => {
                self.settings_notice = Some(err.to_string());
            }
        }
        cx.notify();
    }

    /// Pushes the enabled API keys into the live gateway and refreshes the chat pane.
    fn sync_gateway_keys(&mut self, cx: &mut Context<Self>) {
        self.sync_gateway_metadata(cx);
        self.update_chat_pane(cx);
        self.persist_settings();
        cx.notify();
    }

    /// Creates a named API key, copies it to the clipboard, and applies it immediately.
    fn create_api_key(&mut self, cx: &mut Context<Self>) {
        let name = self.api_key_name_input.read(cx).text().trim().to_owned();
        self.api_key_name_input
            .update(cx, |input, cx| input.set_text(String::new(), cx));

        let entry = ApiKeyEntry::generate(name);
        let new_key = entry.key.clone();
        self.settings.gateway_api_keys.push(entry);
        cx.write_to_clipboard(ClipboardItem::new_string(new_key));
        self.settings_notice = Some(rust_i18n::t!("settings.apikey_copied").into_owned());
        self.sync_gateway_keys(cx);
    }

    /// Flips the enabled flag of a named API key.
    fn toggle_api_key(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(entry) = self
            .settings
            .gateway_api_keys
            .iter_mut()
            .find(|candidate| candidate.id == id)
        {
            entry.enabled = !entry.enabled;
        }
        self.sync_gateway_keys(cx);
    }

    /// Removes a named API key from the persisted settings and the live gateway.
    fn delete_api_key(&mut self, id: &str, cx: &mut Context<Self>) {
        self.settings
            .gateway_api_keys
            .retain(|entry| entry.id != id);
        self.sync_gateway_keys(cx);
    }

    /// Copies a raw API key to the clipboard.
    fn copy_api_key(&mut self, key: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(key));
        self.settings_notice = Some(rust_i18n::t!("settings.apikey_copied").into_owned());
        cx.notify();
    }

    #[expect(
        clippy::too_many_lines,
        reason = "renders navigation sidebar and bottom-left running-model/speed/VRAM/RAM cards"
    )]
    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (status_title, status_color, online) = match &self.last_status {
            EngineStatus::Ready { .. } => (
                rust_i18n::t!("sidebar.model_running").into_owned(),
                theme::synced(),
                true,
            ),
            EngineStatus::Starting { .. } => (
                rust_i18n::t!("workbench.status_starting").into_owned(),
                theme::signal(),
                false,
            ),
            EngineStatus::Failed { .. } => (
                rust_i18n::t!("workbench.status_failed").into_owned(),
                theme::danger(),
                false,
            ),
            EngineStatus::Idle => (
                rust_i18n::t!("status.engine_idle").into_owned(),
                theme::text_muted(),
                false,
            ),
        };

        let running_model = if online {
            self.gateway_models
                .first()
                .cloned()
                .or_else(|| match &self.last_status {
                    EngineStatus::Ready { model_name, .. }
                        if !model_name.to_ascii_lowercase().ends_with(".exe") =>
                    {
                        Some(model_name.clone())
                    }
                    _ => None,
                })
                .or_else(|| {
                    self.selected_model
                        .as_ref()
                        .and_then(|p| p.file_stem())
                        .map(|s| s.to_string_lossy().into_owned())
                })
        } else {
            None
        };

        let gw_summary = self.gateway.as_ref().map_or_default(GatewayHandle::summary);

        let hw = self.telemetry.lock().hardware.clone();
        let vram_line = hw.gpus.first().map(|g| {
            let pct = if g.total_vram_mib > 0 {
                (g.used_vram_mib as f64 / g.total_vram_mib as f64 * 100.0).round() as u32
            } else {
                0
            };
            format!(
                "VRAM {:.1}/{:.1} GiB ({pct}%)",
                g.used_vram_mib as f64 / 1024.0,
                g.total_vram_mib as f64 / 1024.0
            )
        });
        let ram_line = if hw.total_ram_mib > 0 {
            let used = hw.used_ram_mib();
            let pct = (used as f64 / hw.total_ram_mib as f64 * 100.0).round() as u32;
            Some(format!(
                "RAM {:.1}/{:.1} GiB ({pct}%)",
                used as f64 / 1024.0,
                hw.total_ram_mib as f64 / 1024.0
            ))
        } else {
            None
        };

        let in_flight = self
            .gateway
            .as_ref()
            .map_or_default(GatewayHandle::in_flight_requests);
        let is_inferring = !in_flight.is_empty();

        let mut engine_box = div()
            .flex()
            .flex_col()
            .gap(theme::s_4())
            .px(theme::s_8())
            .py(theme::s_8())
            .bg(if is_inferring {
                theme::wash()
            } else {
                theme::card()
            })
            .border(theme::border_1())
            .border_color(if is_inferring {
                theme::signal_line()
            } else {
                theme::line()
            })
            .rounded(theme::r_8())
            .child(
                theme::type_caption(div())
                    .text_color(if is_inferring {
                        theme::signal()
                    } else {
                        status_color
                    })
                    .child(if is_inferring {
                        format!(
                            "⚡ {} ({})",
                            rust_i18n::t!("sidebar.inferring_badge"),
                            in_flight.len()
                        )
                    } else {
                        format!("● {status_title}")
                    }),
            );

        if is_inferring {
            let est_toks: u64 = in_flight.iter().map(|r| r.est_output_tokens).sum();
            engine_box = engine_box
                .child(monitor::render_scifi_pulse_bar(self.anim_phase, true, true))
                .child(
                    theme::type_mono(div())
                        .text_size(theme::fs_11())
                        .text_color(theme::synced())
                        .child(format!("LIVE · ~{est_toks} tok")),
                );
        }

        if let Some(model) = running_model {
            engine_box = engine_box.child(
                theme::type_mono(div())
                    .text_size(theme::fs_11())
                    .overflow_hidden()
                    .child(model),
            );
            let pp_str = gw_summary
                .last_prompt_tokens_per_sec
                .map_or_else(|| "—".to_owned(), |v| format!("{v:.0}"));
            let tg_str = gw_summary
                .last_tokens_per_sec
                .map_or_else(|| "—".to_owned(), |v| format!("{v:.1}"));
            engine_box = engine_box.child(
                theme::type_mono(div())
                    .text_size(theme::fs_11())
                    .text_color(theme::text_muted())
                    .child(format!("PP {pp_str} · TG {tg_str} tok/s")),
            );
        }

        let mut status_card = div().flex().flex_col().gap(theme::s_6()).child(engine_box);

        if vram_line.is_some() || ram_line.is_some() {
            let mut mem_box = div()
                .flex()
                .flex_col()
                .gap(theme::s_2())
                .px(theme::s_8())
                .py(theme::s_6())
                .bg(theme::card())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_8());
            if let Some(vram) = vram_line {
                mem_box = mem_box.child(
                    theme::type_mono(div())
                        .text_size(theme::fs_11())
                        .text_color(theme::text_muted())
                        .child(vram),
                );
            }
            if let Some(ram) = ram_line {
                mem_box = mem_box.child(
                    theme::type_mono(div())
                        .text_size(theme::fs_11())
                        .text_color(theme::text_muted())
                        .child(ram),
                );
            }
            status_card = status_card.child(mem_box);
        }

        let nav_items = Page::ALL.into_iter().map(|page| {
            let active = self.page == page;
            NavItem::new(page.id(), page.label(), active).on_click(cx.listener(
                move |this, _event, _window, cx| {
                    this.page = page;
                    this.notice = None;
                    if page == Page::Config {
                        this.sync_config_studio_context(cx);
                    }
                    cx.notify();
                },
            ))
        });

        div()
            .flex()
            .flex_col()
            .justify_between()
            .w(theme::sidebar_w())
            .h_full()
            .p(theme::s_12())
            .bg(theme::frame())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_16())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme::s_2())
                            .px(theme::s_8())
                            .pt(theme::s_4())
                            .child(
                                theme::type_window_title(div())
                                    .child(rust_i18n::t!("app.name").into_owned()),
                            )
                            .child(
                                theme::type_caption(div())
                                    .child(rust_i18n::t!("app.tagline").into_owned()),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme::s_4())
                            .children(nav_items),
                    ),
            )
            .child(status_card)
    }

    fn render_telemetry_strip(&self) -> impl IntoElement {
        let snap = self.telemetry.lock().clone();
        let hw = &snap.hardware;
        let hist = &snap.history;
        let free_label = rust_i18n::t!("metric.free_prefix");

        let (vram_tile, gpu_tile) = if let Some(gpu) = hw.gpus.first() {
            let used_gb = gpu.used_vram_mib as f64 / 1024.0;
            let total_gb = gpu.total_vram_mib as f64 / 1024.0;
            let free_gb = gpu.free_vram_mib as f64 / 1024.0;
            let short_name = gpu.name.replace("NVIDIA GeForce ", "");
            let vram = MetricTile::new(
                rust_i18n::t!("metric.vram").into_owned(),
                format!("{total_gb:.1} GB"),
                format!("{used_gb:.1}"),
                format!("{free_label} {free_gb:.1} GB · {short_name}"),
                theme::metric_vram(),
                hist.vram.iter().copied(),
            )
            .unit(format!("/ {total_gb:.1} GB"));

            let gpu_t = MetricTile::new(
                rust_i18n::t!("metric.gpu").into_owned(),
                "100%",
                format!("{}", gpu.util_gpu_pct),
                format!("{} °C  ·  {:.0} W", gpu.temp_c, gpu.power_w),
                theme::metric_gpu(),
                hist.gpu_util.iter().copied(),
            )
            .unit("%");
            (vram, gpu_t)
        } else {
            let vram = MetricTile::new(
                rust_i18n::t!("metric.vram").into_owned(),
                "-",
                "--",
                rust_i18n::t!("hw.gpu_none").into_owned(),
                theme::metric_vram(),
                hist.vram.iter().copied(),
            );
            let gpu_t = MetricTile::new(
                rust_i18n::t!("metric.gpu").into_owned(),
                "100%",
                "--",
                "-",
                theme::metric_gpu(),
                hist.gpu_util.iter().copied(),
            );
            (vram, gpu_t)
        };

        let ram_used_gb = hw.used_ram_mib() as f64 / 1024.0;
        let ram_total_gb = hw.total_ram_mib as f64 / 1024.0;
        let ram_free_gb = hw.available_ram_mib as f64 / 1024.0;
        let ram_pct = (hw.ram_ratio() * 100.0).round() as u32;
        let ram_tile = MetricTile::new(
            rust_i18n::t!("metric.ram").into_owned(),
            format!("{ram_total_gb:.1} GB"),
            format!("{ram_used_gb:.1}"),
            format!("{}%  ·  {free_label} {ram_free_gb:.1} GB", ram_pct),
            theme::metric_ram(),
            hist.ram.iter().copied(),
        )
        .unit(format!("/ {ram_total_gb:.1} GB"));

        let cpu_tile = MetricTile::new(
            rust_i18n::t!("metric.cpu").into_owned(),
            "100%",
            format!("{:.0}", hw.cpu_usage_pct),
            format!(
                "{} {}",
                hw.cpu_threads,
                rust_i18n::t!("metric.threads_suffix")
            ),
            theme::metric_cpu(),
            hist.cpu.iter().copied(),
        )
        .unit("%");

        let hw_row = div()
            .flex()
            .w_full()
            .gap(theme::s_8())
            .child(vram_tile)
            .child(gpu_tile)
            .child(ram_tile)
            .child(cpu_tile);

        let speed_row = self.render_model_speed_tiles();

        div()
            .flex()
            .flex_col()
            .w_full()
            .gap(theme::s_8())
            .child(hw_row)
            .child(speed_row)
    }

    /// Renders a row of Argus-style `MetricTile` cards for live model inference speed
    /// (Decode TG, Prefill PP, and TTFT) backed by gateway telemetry and engine speed logs.
    #[expect(
        clippy::too_many_lines,
        reason = "aggregates recent gateway inference speeds into 3 Argus-style MetricTile sparkline cards"
    )]
    fn render_model_speed_tiles(&self) -> impl IntoElement {
        let mut tg_raw: Vec<f32> = Vec::new();
        let mut pp_raw: Vec<f32> = Vec::new();
        let mut ttft_raw: Vec<f32> = Vec::new();
        let mut last_prompt_tok: Option<u64> = None;
        let mut last_cache_pct: Option<u32> = None;
        let mut infer_count: usize = 0;

        if let Some(gw) = &self.gateway {
            for rec in gw.recent_requests(200) {
                let is_infer = rec.path.contains("/chat/completions")
                    || rec.path.contains("/completions")
                    || rec.completion_tokens > 0
                    || rec.tokens_per_sec > 0.0;
                if !is_infer {
                    continue;
                }
                infer_count += 1;
                if rec.tokens_per_sec > 0.0 {
                    tg_raw.push(rec.tokens_per_sec as f32);
                }
                if let Some(pp) = rec.prompt_tokens_per_sec.filter(|&v| v > 0.0) {
                    pp_raw.push(pp as f32);
                }
                if let Some(ttft) = rec.ttft_ms {
                    ttft_raw.push(ttft as f32);
                }
                if rec.prompt_tokens > 0 {
                    last_prompt_tok = Some(rec.prompt_tokens);
                    let pct = ((rec.cached_tokens as f64 / rec.prompt_tokens as f64) * 100.0)
                        .round()
                        .clamp(0.0, 100.0) as u32;
                    last_cache_pct = Some(pct);
                }
            }
        }

        let live_speed = self.supervisor.latest_speed();
        let norm_tail = |vals: &[f32]| -> (Vec<f32>, f32) {
            let start = vals.len().saturating_sub(24);
            let slice = &vals[start..];
            let max_v = slice.iter().copied().fold(0.0_f32, f32::max).max(1.0);
            let samples = slice.iter().map(|&v| (v / max_v).clamp(0.0, 1.0)).collect();
            (samples, max_v)
        };

        let (tg_samples, tg_max) = norm_tail(&tg_raw);
        let (pp_samples, pp_max) = norm_tail(&pp_raw);
        let (ttft_samples, ttft_max) = norm_tail(&ttft_raw);

        let tg_hero = tg_raw
            .last()
            .map(|v| format!("{v:.1}"))
            .or_else(|| {
                live_speed
                    .as_ref()
                    .and_then(|s| s.decode_tps.clone())
                    .map(|s| s.replace("tok/s", "").trim().to_owned())
            })
            .unwrap_or_else(|| "--".to_owned());
        let tg_avg = if tg_raw.is_empty() {
            None
        } else {
            Some(tg_raw.iter().sum::<f32>() / tg_raw.len() as f32)
        };
        let tg_sub = match (tg_avg, last_cache_pct) {
            (Some(avg), Some(hit)) => format!(
                "{} {avg:.1} tok/s  ·  {} {hit}%",
                rust_i18n::t!("metric.avg_prefix"),
                rust_i18n::t!("metric.cache_hit_prefix")
            ),
            (Some(avg), None) => format!("{} {avg:.1} tok/s", rust_i18n::t!("metric.avg_prefix")),
            _ => rust_i18n::t!("metric.speed_idle").into_owned(),
        };
        let tg_tile = MetricTile::new(
            rust_i18n::t!("metric.decode_speed").into_owned(),
            if tg_raw.is_empty() {
                "tok/s".to_owned()
            } else {
                format!("{tg_max:.0} tok/s")
            },
            tg_hero,
            tg_sub,
            theme::synced(),
            tg_samples,
        )
        .unit("tok/s");

        let pp_hero = pp_raw
            .last()
            .map(|v| format!("{v:.1}"))
            .or_else(|| live_speed.as_ref().and_then(|s| s.prompt.clone()))
            .unwrap_or_else(|| "--".to_owned());
        let pp_sub = match last_prompt_tok {
            Some(n) => format!("{} {n} tok", rust_i18n::t!("metric.last_prompt_prefix")),
            None => rust_i18n::t!("metric.speed_idle").into_owned(),
        };
        let pp_tile = MetricTile::new(
            rust_i18n::t!("metric.prefill_speed").into_owned(),
            if pp_raw.is_empty() {
                "tok/s".to_owned()
            } else {
                format!("{pp_max:.0} tok/s")
            },
            pp_hero,
            pp_sub,
            theme::signal(),
            pp_samples,
        )
        .unit("tok/s");

        let (ttft_hero, ttft_unit) = match ttft_raw.last() {
            Some(&ms) if ms >= 1000.0 => (format!("{:.2}", ms / 1000.0), "s"),
            Some(&ms) => (format!("{ms:.0}"), "ms"),
            None => ("--".to_owned(), "ms"),
        };
        let ttft_sub = format!(
            "{} {infer_count}",
            rust_i18n::t!("metric.infer_count_prefix")
        );
        let ttft_tile = MetricTile::new(
            rust_i18n::t!("metric.ttft").into_owned(),
            if ttft_raw.is_empty() {
                "ms".to_owned()
            } else {
                format!("{ttft_max:.0} ms")
            },
            ttft_hero,
            ttft_sub,
            theme::metric_gpu(),
            ttft_samples,
        )
        .unit(ttft_unit);

        div()
            .flex()
            .w_full()
            .gap(theme::s_8())
            .child(tg_tile)
            .child(pp_tile)
            .child(ttft_tile)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "renders Unsloth-style inline preset selector, naming bar, and popover list"
    )]
    fn render_preset_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut container = div()
            .flex()
            .flex_col()
            .gap(theme::s_6())
            .child(theme::type_detail(div()).child(rust_i18n::t!("preset.label").into_owned()));

        let Some(model) = self.selected_model.as_deref() else {
            return container.child(
                theme::type_caption(div())
                    .child(rust_i18n::t!("preset.select_model_first").into_owned()),
            );
        };

        if self.preset_naming.is_some() {
            return container.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .gap(theme::s_8())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.preset_name_input.clone()),
                    )
                    .child(
                        div().flex_shrink_0().child(
                            Button::new(
                                "btn-preset-name-save",
                                rust_i18n::t!("preset.save_action").into_owned(),
                            )
                            .variant(ButtonVariant::Primary)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    this.submit_preset_naming(cx);
                                },
                            )),
                        ),
                    )
                    .child(
                        div().flex_shrink_0().child(
                            Button::new(
                                "btn-preset-name-cancel",
                                rust_i18n::t!("preset.cancel_action").into_owned(),
                            )
                            .variant(ButtonVariant::Subtle)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    this.cancel_preset_naming(cx);
                                },
                            )),
                        ),
                    ),
            );
        }

        let default_for_model = self.presets.default_preset_name(model);
        let current_label = self
            .active_preset_name
            .clone()
            .unwrap_or_else(|| rust_i18n::t!("preset.default_name").into_owned());
        let trigger_label = format!("{current_label} ▾");
        let is_dirty = self.is_preset_dirty(cx);

        let mut bar = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(theme::s_8())
            .child(
                div().flex_shrink_0().child(
                    Button::new("btn-preset-picker", trigger_label)
                        .variant(if self.preset_menu_open {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Standard
                        })
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.preset_menu_open = !this.preset_menu_open;
                            this.confirm_delete_preset = None;
                            cx.notify();
                        })),
                ),
            );

        if self.preset_editing {
            bar = bar
                .child(
                    theme::type_caption(div())
                        .text_color(theme::signal())
                        .child(format!("● {}", rust_i18n::t!("preset.editing_badge"))),
                )
                .child(
                    div().flex_shrink_0().child(
                        Button::new(
                            "btn-preset-edit-save",
                            rust_i18n::t!("preset.update_action").into_owned(),
                        )
                        .variant(ButtonVariant::Primary)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.update_active_preset(cx);
                            },
                        )),
                    ),
                )
                .child(
                    div().flex_shrink_0().child(
                        Button::new(
                            "btn-preset-edit-cancel",
                            rust_i18n::t!("preset.cancel_action").into_owned(),
                        )
                        .variant(ButtonVariant::Subtle)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.cancel_edit_preset(cx);
                            },
                        )),
                    ),
                );
        } else {
            if is_dirty {
                bar = bar.child(
                    theme::type_caption(div())
                        .text_color(theme::signal())
                        .child(format!("● {}", rust_i18n::t!("preset.unsaved"))),
                );
                if self.active_preset_name.is_some() {
                    bar = bar.child(
                        div().flex_shrink_0().child(
                            Button::new(
                                "btn-preset-update",
                                rust_i18n::t!("preset.update_action").into_owned(),
                            )
                            .variant(ButtonVariant::Primary)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    this.update_active_preset(cx);
                                },
                            )),
                        ),
                    );
                }
            }
            if self.active_preset_name.is_some() {
                bar = bar.child(
                    div().flex_shrink_0().child(
                        Button::new(
                            "btn-preset-edit",
                            rust_i18n::t!("preset.edit_action").into_owned(),
                        )
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.begin_edit_preset(cx);
                            },
                        )),
                    ),
                );
            }
        }

        bar = bar
            .child(
                div().flex_shrink_0().child(
                    Button::new(
                        "btn-preset-save-as",
                        rust_i18n::t!("preset.save_as_action").into_owned(),
                    )
                    .variant(ButtonVariant::Standard)
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.begin_new_preset(cx);
                    })),
                ),
            )
            .child(
                div().flex_shrink_0().child(
                    Button::new(
                        "btn-preset-pick-config",
                        rust_i18n::t!("preset.pick_config").into_owned(),
                    )
                    .variant(ButtonVariant::Standard)
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(|this, _event, _window, _cx| {
                        this.pick_config_file();
                    })),
                ),
            )
            .child(
                div().flex_shrink_0().child(
                    Button::new(
                        "btn-preset-new-config",
                        rust_i18n::t!("preset.new_config").into_owned(),
                    )
                    .variant(ButtonVariant::Standard)
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.create_and_edit_config(cx);
                    })),
                ),
            );

        if self.effective_config_path().is_some() {
            let editor_open = self.config_editor.read(cx).is_open();
            bar = bar
                .child(
                    div().flex_shrink_0().child(
                        Button::new(
                            "btn-preset-edit-config",
                            rust_i18n::t!("preset.edit_config").into_owned(),
                        )
                        .variant(if editor_open {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Standard
                        })
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.toggle_config_editor(cx);
                            },
                        )),
                    ),
                )
                .child(
                    div().flex_shrink_0().child(
                        Button::new(
                            "btn-preset-clear-config",
                            rust_i18n::t!("preset.clear_config").into_owned(),
                        )
                        .variant(ButtonVariant::Subtle)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.bind_config_path(None, cx);
                            },
                        )),
                    ),
                );
        }

        container = container.child(bar);

        if self.preset_menu_open {
            let group_presets = self.presets.presets_for_model(model);
            let is_builtin_active = self.active_preset_name.is_none();
            let builtin_prefix = if is_builtin_active { "✓ " } else { "   " };

            let mut menu = div()
                .flex()
                .flex_col()
                .gap(theme::s_6())
                .p(theme::s_8())
                .bg(theme::wash())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_8())
                .child(
                    theme::type_caption(div())
                        .child(rust_i18n::t!("preset.default_section").into_owned()),
                )
                .child(
                    div().flex().items_center().child(
                        Button::new(
                            "btn-preset-pick-default",
                            format!("{builtin_prefix}{}", rust_i18n::t!("preset.default_name")),
                        )
                        .variant(if is_builtin_active {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Subtle
                        })
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.apply_preset(None, cx);
                            },
                        )),
                    ),
                )
                .child(
                    theme::type_caption(div())
                        .child(rust_i18n::t!("preset.custom_section").into_owned()),
                );

            if group_presets.is_empty() {
                menu = menu.child(
                    theme::type_caption(div())
                        .child(rust_i18n::t!("preset.empty_group").into_owned()),
                );
            } else {
                for (idx, preset) in group_presets.iter().enumerate() {
                    let is_active = self
                        .active_preset_name
                        .as_deref()
                        .is_some_and(|active| active.eq_ignore_ascii_case(&preset.name));
                    let is_default =
                        default_for_model.is_some_and(|def| def.eq_ignore_ascii_case(&preset.name));
                    let is_confirming_del = self
                        .confirm_delete_preset
                        .as_deref()
                        .is_some_and(|pending| pending.eq_ignore_ascii_case(&preset.name));
                    let prefix = if is_active { "✓ " } else { "   " };
                    let pick_name = preset.name.clone();
                    let def_name = preset.name.clone();
                    let dup_name = preset.name.clone();
                    let ren_name = preset.name.clone();
                    let remove_name = preset.name.clone();

                    menu = menu.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(theme::s_8())
                            .child(
                                div().flex_1().min_w_0().child(
                                    Button::new(
                                        format!("btn-preset-pick-{idx}"),
                                        format!("{prefix}{}", preset.name),
                                    )
                                    .variant(if is_active {
                                        ButtonVariant::Primary
                                    } else {
                                        ButtonVariant::Subtle
                                    })
                                    .size(ButtonSize::Small)
                                    .on_click(cx.listener(
                                        move |this, _event, _window, cx| {
                                            this.apply_preset(Some(pick_name.clone()), cx);
                                        },
                                    )),
                                ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .flex_shrink_0()
                                    .gap(theme::s_4())
                                    .child(
                                        Button::new(
                                            format!("btn-preset-def-{idx}"),
                                            if is_default {
                                                rust_i18n::t!("preset.is_default").into_owned()
                                            } else {
                                                rust_i18n::t!("preset.set_default").into_owned()
                                            },
                                        )
                                        .variant(if is_default {
                                            ButtonVariant::Primary
                                        } else {
                                            ButtonVariant::Standard
                                        })
                                        .size(ButtonSize::Small)
                                        .on_click(
                                            cx.listener(move |this, _event, _window, cx| {
                                                this.toggle_default_preset(def_name.clone(), cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        Button::new(
                                            format!("btn-preset-dup-{idx}"),
                                            rust_i18n::t!("preset.duplicate_action").into_owned(),
                                        )
                                        .variant(ButtonVariant::Standard)
                                        .size(ButtonSize::Small)
                                        .on_click(
                                            cx.listener(move |this, _event, _window, cx| {
                                                this.duplicate_preset(dup_name.clone(), cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        Button::new(
                                            format!("btn-preset-ren-{idx}"),
                                            rust_i18n::t!("preset.rename_action").into_owned(),
                                        )
                                        .variant(ButtonVariant::Standard)
                                        .size(ButtonSize::Small)
                                        .on_click(
                                            cx.listener(move |this, _event, _window, cx| {
                                                this.begin_rename_preset(ren_name.clone(), cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        Button::new(
                                            format!("btn-preset-del-{idx}"),
                                            if is_confirming_del {
                                                rust_i18n::t!("preset.confirm_delete").into_owned()
                                            } else {
                                                rust_i18n::t!("preset.delete_action").into_owned()
                                            },
                                        )
                                        .variant(if is_confirming_del {
                                            ButtonVariant::Danger
                                        } else {
                                            ButtonVariant::Subtle
                                        })
                                        .size(ButtonSize::Small)
                                        .on_click(
                                            cx.listener(move |this, _event, _window, cx| {
                                                this.delete_preset_step(remove_name.clone(), cx);
                                            }),
                                        ),
                                    ),
                            ),
                    );
                }
            }

            container = container.child(menu);
        }

        container
    }

    #[expect(clippy::too_many_lines, reason = "composed GPUI workbench layout")]
    fn render_workbench(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_running = matches!(
            self.last_status,
            EngineStatus::Starting { .. } | EngineStatus::Ready { .. }
        );
        let pid_suffix = self
            .supervisor
            .pid()
            .map_or_default(|pid| format!("  ·  PID {pid}"));

        let status_line = match &self.last_status {
            EngineStatus::Idle => rust_i18n::t!("workbench.status_idle").into_owned(),
            EngineStatus::Starting { detail, port, .. } => format!(
                "{} (127.0.0.1:{port} · {detail}){pid_suffix}",
                rust_i18n::t!("workbench.status_starting")
            ),
            EngineStatus::Ready { port, .. } => format!(
                "{} (http://127.0.0.1:{port}/v1){pid_suffix}",
                rust_i18n::t!("workbench.status_ready")
            ),
            EngineStatus::Failed { message, exit_code } => match exit_code {
                Some(code) => format!(
                    "{} (exit {code}): {message}",
                    rust_i18n::t!("workbench.status_failed")
                ),
                None => format!("{}: {message}", rust_i18n::t!("workbench.status_failed")),
            },
        };

        let mut launcher_card = Card::new()
            .heading(rust_i18n::t!("workbench.engine_card_title").into_owned())
            .description(rust_i18n::t!("workbench.engine_card_desc").into_owned());

        let has_basalt_exe = self.active_basalt_exe_path(cx).is_some_and(|p| p.exists());
        if !has_basalt_exe {
            launcher_card = launcher_card.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(theme::s_8())
                    .px(theme::s_12())
                    .py(theme::s_8())
                    .bg(theme::wash())
                    .border(theme::border_1())
                    .border_color(theme::signal_line())
                    .rounded(theme::r_8())
                    .child(
                        theme::type_detail(div())
                            .child(rust_i18n::t!("updater.not_installed_hint").into_owned()),
                    )
                    .child(
                        Button::new(
                            "btn-go-settings-basalt",
                            rust_i18n::t!("updater.goto_settings_install").into_owned(),
                        )
                        .variant(ButtonVariant::Primary)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(|this, _ev, _w, cx| {
                            this.page = Page::Settings;
                            cx.notify();
                        })),
                    ),
            );
        }

        if let Some(pyenv_bar) = self.render_python_env_bar(cx) {
            launcher_card = launcher_card.child(pyenv_bar);
        }

        // Prefer the persistent "Added Model Library" so models collected across multiple
        // directories are always one click away; fall back to the last scan when empty.
        let quick_models = {
            let lib = self.library_model_entries();
            if lib.is_empty() {
                self.telemetry.lock().models.clone()
            } else {
                lib
            }
        };
        if !quick_models.is_empty() {
            let groups = group_models_by_dir(&quick_models);
            if !groups.is_empty() {
                let trigger_label = if let Some(sel_path) = &self.selected_model {
                    let parent_short = sel_path
                        .parent()
                        .map_or_default(|p| format_short_dir(p, 26));
                    let stem = sel_path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("model");
                    if parent_short.is_empty() {
                        format!("{stem} ▾")
                    } else {
                        format!("{parent_short}  /  {stem} ▾")
                    }
                } else {
                    format!("{} ▾", rust_i18n::t!("launcher.pick_model_cascader"))
                };

                let total_dirs = groups.len();
                let total_models = quick_models.len();
                launcher_card = launcher_card.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(theme::s_4())
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(theme::type_detail(div()).child(
                                    rust_i18n::t!("launcher.model_cascader_label").into_owned(),
                                ))
                                .child(
                                    theme::type_caption(div())
                                        .text_color(theme::text_muted())
                                        .child(format!(
                                            "{total_dirs} {} · {total_models} {}",
                                            rust_i18n::t!("launcher.cascader_dirs_unit"),
                                            rust_i18n::t!("launcher.cascader_models_unit")
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(theme::s_8())
                                .child(
                                    Button::new("btn-wb-model-cascader", trigger_label)
                                        .variant(if self.model_cascader_open {
                                            ButtonVariant::Primary
                                        } else {
                                            ButtonVariant::Standard
                                        })
                                        .size(ButtonSize::Small)
                                        .on_click(cx.listener(
                                            |this, ev: &gpui::ClickEvent, _window, cx| {
                                                this.model_cascader_open =
                                                    !this.model_cascader_open;
                                                if this.model_cascader_open {
                                                    this.model_cascader_pos = Some(ev.position());
                                                    // Keep level-2 hidden until the user hovers or clicks a directory.
                                                    this.model_cascader_hovered_group = None;
                                                }
                                                cx.notify();
                                            },
                                        )),
                                ),
                        ),
                );
            }
        }

        let internal_port = self.settings.gateway_port.saturating_add(1);
        let active_preset_args = self.active_preset_args();
        let active_config = self.effective_config_path();
        let auto_args_preview = if self.preset_editing {
            auto_launch_args(self.selected_model.as_deref())
        } else {
            default_launch_preview_plan_a(
                self.selected_model.as_deref(),
                active_config.as_deref(),
                active_preset_args.as_deref(),
                internal_port,
            )
        };
        let auto_args_box = div()
            .flex()
            .flex_col()
            .justify_center()
            .w_full()
            .min_w_0()
            .min_h(theme::h_ctl())
            .px(theme::s_12())
            .py(theme::s_8())
            .bg(theme::wash())
            .border(theme::border_1())
            .border_color(theme::line())
            .rounded(theme::r_8())
            .child(if let Some(auto_cmd) = auto_args_preview {
                theme::type_mono(div())
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(theme::text_muted())
                    .child(auto_cmd)
            } else {
                theme::type_caption(div())
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .child(rust_i18n::t!("launcher.auto_args_empty").into_owned())
            });

        let args_block = div()
            .flex()
            .flex_col()
            .gap(theme::s_8())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_4())
                    .child(
                        theme::type_detail(div())
                            .child(rust_i18n::t!("launcher.auto_args_label").into_owned()),
                    )
                    .child(auto_args_box),
            )
            .child(self.render_preset_bar(cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_4())
                    .child(
                        theme::type_detail(div())
                            .child(rust_i18n::t!("launcher.args_label").into_owned()),
                    )
                    .child(self.args_input.clone()),
            );

        if let Some(alias_row) = self.render_workbench_alias_row(cx) {
            launcher_card = launcher_card.child(alias_row);
        }
        if self.api_alias_edit.is_some()
            && let Some(notice) = &self.api_notice
        {
            launcher_card = launcher_card.child(theme::type_detail(div()).child(notice.clone()));
        }
        launcher_card = launcher_card.child(args_block).child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(theme::type_mono(div()).child(status_line))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(theme::s_8())
                        .child(
                            Button::new(
                                "btn-save-cmd",
                                rust_i18n::t!("launcher.save_preset").into_owned(),
                            )
                            .variant(ButtonVariant::Standard)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    this.save_command_preset(cx);
                                },
                            )),
                        )
                        .child(if is_running {
                            Button::new(
                                "btn-stop-engine",
                                rust_i18n::t!("workbench.stop_action").into_owned(),
                            )
                            .variant(ButtonVariant::Danger)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    this.stop_engine(cx);
                                },
                            ))
                        } else {
                            Button::new(
                                "btn-start-engine",
                                rust_i18n::t!("workbench.start_action").into_owned(),
                            )
                            .variant(ButtonVariant::Primary)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    this.start_engine(cx);
                                },
                            ))
                        }),
                ),
        );

        if let Some(speed) = self.supervisor.latest_speed() {
            let summary = format!(
                "decode={}  ·  ttft={}  ·  pp={}  ·  hit={}",
                speed.decode_tps.as_deref().unwrap_or("-"),
                speed.ttft.as_deref().unwrap_or("-"),
                speed.prompt.as_deref().unwrap_or("-"),
                speed.cache_hit.as_deref().unwrap_or("-"),
            );
            launcher_card = launcher_card.child(theme::type_mono(div()).child(summary));
        }

        if let Some(notice) = &self.notice {
            launcher_card = launcher_card.child(theme::type_detail(div()).child(notice.clone()));
        }

        div()
            .flex()
            .flex_col()
            .gap(theme::s_16())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        theme::type_page_title(div())
                            .child(rust_i18n::t!("workbench.title").into_owned()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(theme::s_8())
                            .child(
                                Button::new(
                                    "btn-api-models-help",
                                    rust_i18n::t!("api_models.help_button").into_owned(),
                                )
                                .variant(if self.api_help_open {
                                    ButtonVariant::Primary
                                } else {
                                    ButtonVariant::Standard
                                })
                                .size(ButtonSize::Small)
                                .on_click(cx.listener(
                                    |this, _event, _window, cx| {
                                        this.toggle_api_help(cx);
                                    },
                                )),
                            )
                            .child(
                                Button::new(
                                    "btn-seamless-restart",
                                    rust_i18n::t!("workbench.seamless_restart").into_owned(),
                                )
                                .variant(ButtonVariant::Standard)
                                .size(ButtonSize::Small)
                                .tooltip(
                                    rust_i18n::t!("workbench.seamless_restart_hint").into_owned(),
                                )
                                .on_click(cx.listener(
                                    |this, _event, _window, cx| {
                                        this.seamless_restart_ui(cx);
                                    },
                                )),
                            )
                            .child(
                                Button::new(
                                    "btn-open-logs",
                                    rust_i18n::t!("nav.logs").into_owned(),
                                )
                                .variant(ButtonVariant::Standard)
                                .size(ButtonSize::Small)
                                .on_click(cx.listener(
                                    |this, _event, _window, cx| {
                                        this.page = Page::Logs;
                                        cx.notify();
                                    },
                                )),
                            ),
                    ),
            )
            .child(self.render_update_banner(cx))
            .child(if self.api_help_open {
                self.render_api_help_card(cx).into_any_element()
            } else {
                div().into_any_element()
            })
            .child(monitor::render_scifi_inference_banner(
                &self
                    .gateway
                    .as_ref()
                    .map_or_default(GatewayHandle::in_flight_requests),
                self.anim_phase,
                true,
            ))
            .child(self.render_telemetry_strip())
            .child(launcher_card)
            .child(self.config_editor.clone())
    }

    fn render_update_banner(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        if let Some(Ok(res)) = &self.update_check
            && (res.update_available || self.update_installing)
        {
            let text = if self.update_installing {
                let stage_key = match self.update_stage.as_deref() {
                    Some("verifying") => "updater.stage_verifying",
                    Some("extracting") => "updater.stage_extracting",
                    Some("installing") => "updater.stage_installing",
                    _ => "updater.stage_downloading",
                };
                format!(
                    "Basalt {} · {}",
                    res.latest.tag_name,
                    rust_i18n::t!(stage_key)
                )
            } else {
                format!(
                    "{}: {} ({})",
                    rust_i18n::t!("updater.new_available"),
                    res.latest.tag_name,
                    res.latest.transport.label()
                )
            };
            return div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(theme::s_8())
                .px(theme::s_12())
                .py(theme::s_8())
                .bg(theme::card())
                .border(theme::border_1())
                .border_color(theme::signal_line())
                .rounded(theme::r_8())
                .child(theme::type_detail(div()).child(text))
                .child(
                    Button::new(
                        "btn-wb-install-update",
                        rust_i18n::t!("updater.install_action").into_owned(),
                    )
                    .variant(ButtonVariant::Primary)
                    .size(ButtonSize::Small)
                    .disabled(self.update_installing)
                    .on_click(cx.listener(|this, _ev, _w, cx| {
                        this.install_basalt_update(cx);
                    })),
                )
                .into_any_element();
        }
        div().into_any_element()
    }

    fn render_models(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let window_width = f32::from(window.bounds().size.width);

        let sub_tab_segment = segmented_track().children(
            [
                (ModelsSubTab::Local, "models.tab_local", "seg-models-local"),
                (ModelsSubTab::Hub, "models.tab_hub", "seg-models-hub"),
            ]
            .into_iter()
            .map(|(tab, label_key, id)| {
                let selected = self.models_sub_tab == tab;
                SegmentOption::new(id, rust_i18n::t!(label_key).into_owned(), selected).on_click(
                    cx.listener(move |this, _event, _window, cx| {
                        this.models_sub_tab = tab;
                        cx.notify();
                    }),
                )
            }),
        );

        let help_button = Button::new(
            "btn-settings-api-help",
            rust_i18n::t!("api_models.help_button").into_owned(),
        )
        .variant(if self.api_help_open {
            ButtonVariant::Primary
        } else {
            ButtonVariant::Standard
        })
        .size(ButtonSize::Small)
        .on_click(cx.listener(|this, _event, _window, cx| {
            this.toggle_api_help(cx);
        }));

        let header_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .w_full()
            .min_w_0()
            .gap(theme::s_8())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .child(
                        theme::type_page_title(div())
                            .child(rust_i18n::t!("models.title").into_owned()),
                    )
                    .child(
                        theme::type_caption(div())
                            .child(rust_i18n::t!("models.page_subtitle").into_owned()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme::s_8())
                    .child(div().flex_shrink_0().child(sub_tab_segment))
                    .child(div().flex_shrink_0().child(help_button)),
            );

        let mut root = div().flex().flex_col().gap(theme::s_16()).child(header_row);

        if self.models_sub_tab == ModelsSubTab::Hub {
            return root.child(self.hub_pane.clone());
        }

        // --- Stats strip + workspace (list | inspector) -----------------------------------
        let rows = self.workspace_rows();
        root = root.child(self.render_workspace_stats(&rows));

        let inspector = self.render_workspace_inspector(&rows, cx);
        if window_width <= 1080.0 {
            // Narrow windows stack the inspector below the list; rows only switch to the
            // two-line layout at <=720.
            root = root
                .child(self.render_workspace_list(&rows, window_width <= 720.0, cx))
                .child(inspector);
        } else {
            root = root.child(
                div()
                    .flex()
                    .flex_row()
                    .items_start()
                    .w_full()
                    .min_w_0()
                    .gap(theme::s_12())
                    .child(
                        self.render_workspace_list(&rows, false, cx)
                            .flex_1()
                            .min_w_0(),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(theme::inspector_w())
                            .child(inspector),
                    ),
            );
        }

        // --- Model sources & scan (collapsible) -------------------------------------------
        root = root.child(self.render_models_source_card(cx));

        if self.api_help_open {
            root = root.child(self.render_api_help_card(cx).into_any_element());
        }
        root
    }

    /// Joins the persisted model library with API index rows, per-model presets, config-file
    /// facts, pins, and hardware facts into display rows for the workspace list.
    fn workspace_rows(&self) -> Vec<WorkspaceRow> {
        let library = self.library_model_entries();
        let api_rows = self.api_runtime.ui_rows();
        let hardware = self.telemetry.lock().hardware.clone();
        let free_vram_mib: u64 = hardware.gpus.iter().map(|gpu| gpu.free_vram_mib).sum();
        let total_vram_mib: u64 = hardware.gpus.iter().map(|gpu| gpu.total_vram_mib).sum();
        let pinned = &self.settings.pinned_models;

        let mut cache = self.config_facts_cache.lock();
        let mut rows = Vec::with_capacity(library.len());
        for model in library {
            let api = api_rows.iter().find(|row| {
                row.path
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&model.path.to_string_lossy())
            });
            let default_preset = self
                .presets
                .default_preset_name(&model.path)
                .map(str::to_owned);
            let preset_names = self
                .presets
                .presets_for_model(&model.path)
                .iter()
                .map(|preset| preset.name.clone())
                .collect();
            let bound_config = default_preset
                .as_deref()
                .and_then(|name| self.presets.find_preset(&model.path, name))
                .and_then(|preset| preset.config_path.as_deref())
                .map(PathBuf::from);
            let facts = bound_config
                .as_deref()
                .and_then(|path| read_config_facts(path, &mut cache));
            let context_len = facts
                .as_ref()
                .and_then(|facts| facts.max_context)
                .unwrap_or(DEFAULT_ESTIMATE_CONTEXT);
            let estimate = basalt_hub::vram::estimate_fit(
                model.size_bytes,
                context_len,
                free_vram_mib,
                hardware.available_ram_mib,
            );
            rows.push(WorkspaceRow {
                path: model.path.clone(),
                name: model.name.clone(),
                size_bytes: model.size_bytes,
                format: format_label(&model.path),
                quant: derive_quantization(&model.name),
                alias: api
                    .map(|row| row.alias.clone())
                    .filter(|alias| !alias.trim().is_empty()),
                hash: api.map(|row| row.hash.clone()),
                is_running: api.is_some_and(|row| row.is_running),
                is_loading: api.is_some_and(|row| row.is_loading),
                is_auto_default: api.is_some_and(|row| row.is_auto_default),
                last_success_unix_ms: api.map_or(0, |row| row.last_success_unix_ms),
                pinned: pinned
                    .iter()
                    .any(|entry| entry.eq_ignore_ascii_case(&model.path.to_string_lossy())),
                facts,
                bound_config,
                preset_names,
                default_preset,
                est_total_mib: estimate.total_mib,
                total_vram_mib,
            });
        }
        rows
    }

    /// Renders the four-stat summary strip above the workspace list.
    fn render_workspace_stats(&self, rows: &[WorkspaceRow]) -> impl IntoElement {
        let counts = filter_counts(rows);
        let vram_text = {
            let (gpus_empty, free_vram_mib) = {
                let hardware = self.telemetry.lock();
                (
                    hardware.hardware.gpus.is_empty(),
                    hardware
                        .hardware
                        .gpus
                        .iter()
                        .map(|gpu| gpu.free_vram_mib)
                        .sum::<u64>(),
                )
            };
            if gpus_empty {
                "\u{2014}".to_owned()
            } else {
                format!("{} GiB", fmt_mib_gib(free_vram_mib))
            }
        };
        let default_count = rows.iter().filter(|row| row.is_auto_default).count();
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .w_full()
            .min_w_0()
            .gap(theme::s_8())
            .child(workspace_stat_card(
                &rust_i18n::t!("models.stats_total"),
                counts[0].to_string(),
            ))
            .child(workspace_stat_card(
                &rust_i18n::t!("models.stats_running"),
                counts[1].to_string(),
            ))
            .child(workspace_stat_card(
                &rust_i18n::t!("models.stats_default"),
                default_count.to_string(),
            ))
            .child(workspace_stat_card(
                &rust_i18n::t!("models.stats_vram"),
                vram_text,
            ))
    }
    /// Renders the search / filter / sort toolbar plus the model row list. When `stacked` is
    /// true (windows <=720 wide) each row uses the two-line layout with actions below the meta.
    #[expect(
        clippy::too_many_lines,
        reason = "composes the workspace toolbar, filter chips, and per-row start/pin controls"
    )]
    fn render_workspace_list(
        &self,
        rows: &[WorkspaceRow],
        stacked: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let query = self.models_search_query.clone();
        let visible = filter_and_sort(rows, &query, self.models_filter, self.models_sort);
        let counts = filter_counts(rows);

        let filter_chip =
            |label: String, count: usize, filter: ModelsFilter, active: bool, id: &'static str| {
                let selected = active;
                Button::new(id, format!("{label} ({count})"))
                    .variant(if selected {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Standard
                    })
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.models_filter = filter;
                        cx.notify();
                    }))
            };
        let filter_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(theme::s_6())
            .child(filter_chip(
                rust_i18n::t!("models.filter_all").into_owned(),
                counts[0],
                ModelsFilter::All,
                self.models_filter == ModelsFilter::All,
                "btn-ws-filter-all",
            ))
            .child(filter_chip(
                rust_i18n::t!("models.filter_running").into_owned(),
                counts[1],
                ModelsFilter::Running,
                self.models_filter == ModelsFilter::Running,
                "btn-ws-filter-running",
            ))
            .child(filter_chip(
                rust_i18n::t!("models.filter_vision").into_owned(),
                counts[2],
                ModelsFilter::Vision,
                self.models_filter == ModelsFilter::Vision,
                "btn-ws-filter-vision",
            ))
            .child(filter_chip(
                rust_i18n::t!("models.filter_mtp").into_owned(),
                counts[3],
                ModelsFilter::Mtp,
                self.models_filter == ModelsFilter::Mtp,
                "btn-ws-filter-mtp",
            ))
            .child(filter_chip(
                rust_i18n::t!("models.filter_pinned").into_owned(),
                counts[4],
                ModelsFilter::Pinned,
                self.models_filter == ModelsFilter::Pinned,
                "btn-ws-filter-pinned",
            ));

        let sort_segment = segmented_track().children(
            [
                (ModelsSort::Name, "models.sort_name", "seg-ws-sort-name"),
                (ModelsSort::Fit, "models.sort_fit", "seg-ws-sort-fit"),
                (ModelsSort::Size, "models.sort_size", "seg-ws-sort-size"),
            ]
            .into_iter()
            .map(|(sort, label_key, id)| {
                let selected = self.models_sort == sort;
                SegmentOption::new(id, rust_i18n::t!(label_key).into_owned(), selected).on_click(
                    cx.listener(move |this, _event, _window, cx| {
                        this.models_sort = sort;
                        cx.notify();
                    }),
                )
            }),
        );

        let toolbar = div()
            .flex()
            .flex_col()
            .gap(theme::s_6())
            .w_full()
            .min_w_0()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(theme::s_6())
                    .w_full()
                    .min_w_0()
                    .child(
                        div()
                            .flex_1()
                            .min_w(theme::inspector_w() * 0.5)
                            .child(self.models_search_input.clone()),
                    )
                    .child(
                        div().flex_shrink_0().child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(theme::s_4())
                                .child(
                                    theme::type_caption(div())
                                        .child(rust_i18n::t!("models.sort_label").into_owned()),
                                )
                                .child(sort_segment),
                        ),
                    ),
            )
            .child(filter_row);

        let mut list = div()
            .flex()
            .flex_col()
            .gap(theme::s_8())
            .w_full()
            .min_w_0()
            .child(toolbar);

        if rows.is_empty() {
            list = list.child(
                Card::new().child(
                    theme::type_dense(div())
                        .whitespace_normal()
                        .child(rust_i18n::t!("models.library_empty").into_owned()),
                ),
            );
            return list;
        }

        if visible.is_empty() {
            list = list.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(theme::s_8())
                    .w_full()
                    .min_w_0()
                    .p(theme::s_12())
                    .child(
                        theme::type_dense(div())
                            .whitespace_normal()
                            .child(rust_i18n::t!("models.empty_filtered").into_owned()),
                    )
                    .child(
                        div().flex_shrink_0().child(
                            Button::new(
                                "btn-ws-clear-filters",
                                rust_i18n::t!("models.clear_filters").into_owned(),
                            )
                            .variant(ButtonVariant::Standard)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    this.models_filter = ModelsFilter::All;
                                    this.models_search_query.clear();
                                    this.models_search_input.update(cx, |input, cx| {
                                        input.set_text(String::new(), cx);
                                    });
                                    cx.notify();
                                },
                            )),
                        ),
                    ),
            );
            return list;
        }

        for idx in visible {
            list = list.child(self.render_workspace_row(&rows[idx], stacked, cx));
        }

        list.child(
            theme::type_caption(div())
                .whitespace_normal()
                .child(rust_i18n::t!("models.list_hint").into_owned()),
        )
    }

    /// Renders one model row: selection target plus inline start/stop and pin buttons.
    #[expect(
        clippy::too_many_lines,
        reason = "composes badges, meta line, and guarded action buttons for one model row"
    )]
    fn render_workspace_row(
        &self,
        row: &WorkspaceRow,
        stacked: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let path_str = row.path.to_string_lossy().into_owned();
        let selected = self
            .models_workspace_selected
            .as_deref()
            .is_some_and(|selected| {
                selected
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&row.path.to_string_lossy())
            });

        let mut badges: Vec<String> = Vec::new();
        if row.is_running {
            badges.push(rust_i18n::t!("api_models.badge_running").into_owned());
        }
        if row.is_loading {
            badges.push(rust_i18n::t!("api_models.badge_loading").into_owned());
        }
        if row.is_auto_default {
            badges.push(rust_i18n::t!("api_models.badge_default").into_owned());
        }
        if row.pinned {
            badges.push(rust_i18n::t!("models.pinned_badge").into_owned());
        }
        let mut meta_parts = vec![
            fmt_gib(row.size_bytes),
            row.format.to_owned(),
            row.quant.clone().unwrap_or_else(|| "\u{2014}".to_owned()),
        ];
        if let Some(alias) = &row.alias {
            meta_parts.push(format!(
                "{}: {alias}",
                rust_i18n::t!("api_models.alias_label")
            ));
        }

        let mut left = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .gap(theme::s_2())
            .child(theme::type_dense(div()).child(row.name.clone()))
            .child(
                theme::type_caption(div())
                    .whitespace_normal()
                    .child(meta_parts.join("  ·  ")),
            );
        if !badges.is_empty() {
            left = left.child(theme::type_caption(div()).child(badges.join("  ·  ")));
        }

        // Engine-busy policy: this row's model can only be started when no other model
        // occupies the engine; starting always goes through select_model_path + start_engine.
        let engine_busy = !matches!(
            self.last_status,
            EngineStatus::Idle | EngineStatus::Failed { .. }
        );
        let (action_label, action_enabled, action) = if row.is_running || row.is_loading {
            (
                rust_i18n::t!("models.row_stop").into_owned(),
                true,
                WorkspaceAction::Stop,
            )
        } else if engine_busy {
            (
                rust_i18n::t!("models.row_start").into_owned(),
                false,
                WorkspaceAction::Start,
            )
        } else {
            (
                rust_i18n::t!("models.row_start").into_owned(),
                true,
                WorkspaceAction::Start,
            )
        };
        let busy_hint =
            (!action_enabled).then(|| rust_i18n::t!("models.engine_busy_hint").into_owned());

        let action_path = path_str.clone();
        let mut actions = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(theme::s_6())
            .child(
                Button::new(format!("btn-ws-row-action-{path_str}"), action_label)
                    .variant(ButtonVariant::Primary)
                    .size(ButtonSize::Small)
                    .disabled(!action_enabled)
                    .on_click(cx.listener(move |this, _event, _window, cx| match action {
                        WorkspaceAction::Start => {
                            this.workspace_start_model(action_path.as_str(), cx);
                        }
                        WorkspaceAction::Stop => this.stop_engine(cx),
                    })),
            );
        if let Some(hint) = busy_hint {
            actions = actions.child(theme::type_caption(div()).whitespace_normal().child(hint));
        }
        let pin_label = if row.pinned {
            rust_i18n::t!("models.unpin_action").into_owned()
        } else {
            rust_i18n::t!("models.pin_action").into_owned()
        };
        let pin_path = path_str.clone();
        actions = actions.child(
            Button::new(format!("btn-ws-row-pin-{path_str}"), pin_label)
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Small)
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.toggle_pin_model(pin_path.as_str(), cx);
                })),
        );
        // Row action buttons must not trigger the row-selection click below.
        let actions = div()
            .flex_shrink_0()
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(actions);

        // .id() lifts the row into Stateful<Div>, which is what carries the chainable
        // on_click interactivity in this GPUI snapshot.
        let mut row_el = div()
            .id(format!("ws-model-row-{path_str}"))
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(theme::s_8())
            .w_full()
            .min_w_0()
            .p(theme::s_8())
            .bg(if selected {
                theme::wash()
            } else {
                theme::card()
            })
            .border(theme::border_1())
            .border_color(if selected {
                theme::signal()
            } else {
                theme::line()
            })
            .rounded(theme::r_8())
            .cursor_pointer()
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.models_workspace_selected = Some(PathBuf::from(path_str.clone()));
                // A stale inline alias edit belongs to the previous selection.
                this.api_alias_edit = None;
                this.api_notice = None;
                cx.notify();
            }))
            .child(left)
            .child(actions);

        if stacked {
            // <=720px: stack the meta block above the action buttons.
            row_el = row_el.flex().flex_col().items_start();
        }
        row_el
    }

    /// Renders the collapsible model-sources card: directory input, folder picker, import,
    /// rescan, and the pending scan results with per-item add buttons.
    #[expect(
        clippy::too_many_lines,
        reason = "composes the collapsible source card, scan results, and add-all control"
    )]
    fn render_models_source_card(&self, cx: &mut Context<Self>) -> Card {
        let scanned_models = self.telemetry.lock().models.clone();
        let pending = scanned_models
            .iter()
            .filter(|model| !self.is_in_library(&model.path))
            .count();
        let summary = rust_i18n::t!("models.source_summary")
            .replace("{library}", &self.settings.library_models.len().to_string())
            .replace("{pending}", &pending.to_string());

        let toggle_label = if self.models_source_open {
            rust_i18n::t!("models.source_collapse").into_owned()
        } else {
            rust_i18n::t!("models.source_expand").into_owned()
        };
        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(theme::s_8())
            .w_full()
            .min_w_0()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .child(
                        theme::type_card_heading(div())
                            .child(rust_i18n::t!("models.source_title").into_owned()),
                    )
                    .child(
                        theme::type_caption(div())
                            .whitespace_normal()
                            .child(summary),
                    ),
            )
            .child(
                div().flex_shrink_0().child(
                    Button::new("btn-ws-source-toggle", toggle_label)
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.models_source_open = !this.models_source_open;
                            cx.notify();
                        })),
                ),
            );

        let mut card = Card::new().child(header);
        if !self.models_source_open {
            return card;
        }

        card = card.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .w_full()
                .min_w_0()
                .gap(theme::s_8())
                .child(
                    div()
                        .flex_1()
                        .min_w(theme::inspector_w())
                        .child(self.models_dir_input.clone()),
                )
                .child(
                    div().flex_shrink_0().child(
                        Button::new(
                            "btn-models-pick-folder",
                            rust_i18n::t!("models.pick_folder").into_owned(),
                        )
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.pick_models_folder(cx);
                            },
                        )),
                    ),
                )
                .child(
                    div().flex_shrink_0().child(
                        Button::new(
                            "btn-models-import",
                            rust_i18n::t!("models.import_action").into_owned(),
                        )
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.pick_import_model(cx);
                            },
                        )),
                    ),
                )
                .child(
                    div().flex_shrink_0().child(
                        Button::new(
                            "btn-models-rescan",
                            rust_i18n::t!("models.scan_action").into_owned(),
                        )
                        .variant(ButtonVariant::Primary)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.rescan_models(cx);
                            },
                        )),
                    ),
                ),
        );

        if scanned_models.is_empty() {
            return card.child(
                theme::type_dense(div())
                    .whitespace_normal()
                    .child(rust_i18n::t!("models.empty_desc").into_owned()),
            );
        }

        let scan_header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(theme::s_8())
            .w_full()
            .min_w_0()
            .child(
                theme::type_card_heading(div())
                    .child(rust_i18n::t!("models.scan_results_title").into_owned()),
            )
            .child(
                div().flex_shrink_0().child(
                    Button::new(
                        "btn-models-add-all",
                        rust_i18n::t!("models.add_all_action").into_owned(),
                    )
                    .variant(ButtonVariant::Primary)
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.add_all_scanned_models(cx);
                    })),
                ),
            );
        card = card.child(scan_header);

        for (idx, model) in scanned_models.iter().enumerate() {
            let model_path = model.path.clone();
            let added = self.is_in_library(&model.path);
            let size_gib = model.size_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
            let meta = format!("{size_gib:.2} GiB  \u{2014}  {}", model.path.display());

            let left = div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .gap(theme::s_2())
                .child(theme::type_dense(div()).child(model.name.clone()))
                .child(theme::type_caption(div()).whitespace_normal().child(meta));

            let right = div().flex_shrink_0().child(
                Button::new(
                    format!("btn-add-model-{idx}"),
                    if added {
                        rust_i18n::t!("models.added_badge").into_owned()
                    } else {
                        rust_i18n::t!("models.add_action").into_owned()
                    },
                )
                .variant(if added {
                    ButtonVariant::Standard
                } else {
                    ButtonVariant::Primary
                })
                .size(ButtonSize::Small)
                .disabled(added)
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.add_model_to_library(model_path.clone(), cx);
                })),
            );

            card = card.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(theme::s_8())
                    .w_full()
                    .min_w_0()
                    .child(left)
                    .child(right),
            );
        }
        card
    }
    /// Renders the right-hand inspector for the selected workspace row: runtime & VRAM
    /// facts, API access controls, and launch configuration entry points.
    #[expect(
        clippy::too_many_lines,
        reason = "composes the runtime, API, and launch-config sections of the inspector"
    )]
    fn render_workspace_inspector(
        &self,
        rows: &[WorkspaceRow],
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let Some(selected) = self.models_workspace_selected.as_deref() else {
            return div()
                .flex()
                .flex_col()
                .gap(theme::s_8())
                .w_full()
                .min_w_0()
                .p(theme::s_12())
                .bg(theme::card())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_8())
                .child(
                    theme::type_dense(div())
                        .whitespace_normal()
                        .child(rust_i18n::t!("models.inspector_empty").into_owned()),
                );
        };
        let Some(row) = rows.iter().find(|row| {
            row.path
                .to_string_lossy()
                .eq_ignore_ascii_case(&selected.to_string_lossy())
        }) else {
            return div()
                .flex()
                .flex_col()
                .gap(theme::s_8())
                .w_full()
                .min_w_0()
                .p(theme::s_12())
                .bg(theme::card())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_8())
                .child(
                    theme::type_dense(div())
                        .whitespace_normal()
                        .child(rust_i18n::t!("models.inspector_empty").into_owned()),
                );
        };

        let path_for_copy = row.path.clone();
        let path_for_remove = row.path.clone();

        // --- Header: name, path, copy, remove ------------------------------------------------
        let header = div()
            .flex()
            .flex_col()
            .gap(theme::s_4())
            .w_full()
            .min_w_0()
            .child(theme::type_card_heading(div()).child(row.name.clone()))
            .child(
                theme::type_mono(div())
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .child(row.path.display().to_string()),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(theme::s_6())
                    .child(
                        Button::new(
                            "btn-ws-copy-path",
                            rust_i18n::t!("models.copy_path").into_owned(),
                        )
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.copy_model_path(&path_for_copy, cx);
                            },
                        )),
                    )
                    .child(
                        Button::new(
                            "btn-ws-remove-model",
                            rust_i18n::t!("models.remove_from_library").into_owned(),
                        )
                        .variant(ButtonVariant::Danger)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.remove_model_from_library(
                                    &path_for_remove.to_string_lossy(),
                                    cx,
                                );
                            },
                        )),
                    ),
            );

        // --- Runtime & VRAM section ----------------------------------------------------------
        let hardware = self.telemetry.lock();
        let free_vram_mib: u64 = hardware
            .hardware
            .gpus
            .iter()
            .map(|gpu| gpu.free_vram_mib)
            .sum();
        let est_vram_text = if row.total_vram_mib == 0 {
            format!("{} GiB", fmt_mib_gib(row.est_total_mib))
        } else {
            format!(
                "{} / {} GiB",
                fmt_mib_gib(row.est_total_mib),
                fmt_mib_gib(row.total_vram_mib)
            )
        };
        let available_vram_text = if hardware.hardware.gpus.is_empty() {
            "\u{2014}".to_owned()
        } else {
            format!("{} GiB", fmt_mib_gib(free_vram_mib))
        };
        let decode_text = {
            let alias = row.alias.as_deref();
            self.gateway.as_ref().and_then(|gateway| {
                gateway.recent_requests(64).into_iter().find_map(|record| {
                    (record.path.contains("/chat/completions")
                        && record.tokens_per_sec > 0.0
                        && alias.is_some_and(|alias| {
                            record
                                .model
                                .as_deref()
                                .is_some_and(|model| model.eq_ignore_ascii_case(alias))
                        }))
                    .then(|| format!("{:.1} tok/s", record.tokens_per_sec))
                })
            })
        };
        let decode_text = decode_text.unwrap_or_else(|| "\u{2014}".to_owned());
        drop(hardware);

        let vision_label = match &row.facts {
            Some(facts) if facts.vision_enabled => {
                rust_i18n::t!("models.cap_vision_on").into_owned()
            }
            Some(_) => rust_i18n::t!("models.cap_vision_off").into_owned(),
            None => rust_i18n::t!("models.cap_unknown_vision").into_owned(),
        };
        let mtp_label = match &row.facts {
            Some(facts) if facts.drafter_enabled => rust_i18n::t!("models.cap_mtp_on").into_owned(),
            Some(_) => rust_i18n::t!("models.cap_mtp_off").into_owned(),
            None => rust_i18n::t!("models.cap_unknown_mtp").into_owned(),
        };
        let quant_text = row.quant.as_deref().map_or_else(
            || rust_i18n::t!("models.quant_unknown").into_owned(),
            str::to_owned,
        );
        let context_text = row
            .facts
            .as_ref()
            .and_then(|facts| facts.max_context)
            .map_or_else(|| "\u{2014}".to_owned(), format_context_label);

        let runtime_section = div()
            .flex()
            .flex_col()
            .gap(theme::s_4())
            .w_full()
            .min_w_0()
            .child(
                theme::type_card_heading(div())
                    .child(rust_i18n::t!("models.section_runtime").into_owned()),
            )
            .child(setting_row(
                rust_i18n::t!("models.vram_estimate_label").into_owned(),
                theme::type_detail(div()).child(est_vram_text),
            ))
            .child(setting_row(
                rust_i18n::t!("models.vram_available_label").into_owned(),
                theme::type_detail(div()).child(available_vram_text),
            ))
            .child(setting_row(
                rust_i18n::t!("models.context_label").into_owned(),
                theme::type_detail(div()).child(context_text),
            ))
            .child(setting_row(
                rust_i18n::t!("models.decode_label").into_owned(),
                theme::type_detail(div()).child(decode_text),
            ))
            .child(setting_row(
                rust_i18n::t!("models.quant_label").into_owned(),
                theme::type_detail(div()).child(quant_text),
            ))
            .child(
                theme::type_caption(div())
                    .whitespace_normal()
                    .child(rust_i18n::t!("models.estimate_note").into_owned()),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(theme::s_6())
                    .w_full()
                    .min_w_0()
                    .child(
                        div()
                            .flex_shrink_0()
                            .p(theme::s_4())
                            .bg(theme::wash())
                            .border(theme::border_1())
                            .border_color(theme::line())
                            .rounded(theme::r_4())
                            .child(theme::type_caption(div()).child(vision_label)),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .p(theme::s_4())
                            .bg(theme::wash())
                            .border(theme::border_1())
                            .border_color(theme::line())
                            .rounded(theme::r_4())
                            .child(theme::type_caption(div()).child(mtp_label)),
                    ),
            );
        // --- API access section --------------------------------------------------------------
        let mut api_section = div()
            .flex()
            .flex_col()
            .gap(theme::s_4())
            .w_full()
            .min_w_0()
            .child(
                theme::type_card_heading(div())
                    .child(rust_i18n::t!("models.section_api").into_owned()),
            );

        match &row.hash {
            None => {
                api_section = api_section.child(
                    theme::type_caption(div())
                        .whitespace_normal()
                        .child(rust_i18n::t!("api_models.model_indexing").into_owned()),
                );
            }
            Some(hash) => {
                let alias_text = row
                    .alias
                    .as_deref()
                    .map_or_else(|| "\u{2014}".to_owned(), str::to_owned);
                let is_editing = matches!(
                    &self.api_alias_edit,
                    Some(ApiAliasEditTarget::Model { hash: active }) if *active == *hash
                );
                let mut alias_row = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme::s_6())
                    .w_full()
                    .min_w_0()
                    .child(
                        theme::type_detail(div())
                            .child(rust_i18n::t!("api_models.alias_label").into_owned()),
                    )
                    .child(theme::type_mono(div()).child(alias_text));
                if is_editing {
                    let hash_for_save = hash.clone();
                    alias_row = alias_row
                        .child(div().flex_1().min_w_0().child(self.api_alias_input.clone()))
                        .child(
                            div().flex_shrink_0().child(
                                Button::new(
                                    "btn-ws-alias-save",
                                    rust_i18n::t!("api_models.save_alias").into_owned(),
                                )
                                .variant(ButtonVariant::Primary)
                                .size(ButtonSize::Small)
                                .on_click(cx.listener(
                                    move |this, _event, _window, cx| {
                                        this.save_api_alias(&hash_for_save, cx);
                                    },
                                )),
                            ),
                        )
                        .child(
                            div().flex_shrink_0().child(
                                Button::new(
                                    "btn-ws-alias-cancel",
                                    rust_i18n::t!("api_models.cancel").into_owned(),
                                )
                                .variant(ButtonVariant::Subtle)
                                .size(ButtonSize::Small)
                                .on_click(cx.listener(
                                    |this, _event, _window, cx| {
                                        this.cancel_api_alias_edit(cx);
                                    },
                                )),
                            ),
                        );
                } else {
                    let hash_for_button = hash.clone();
                    alias_row = alias_row.child(
                        div().flex_shrink_0().child(
                            Button::new(
                                "btn-ws-alias-edit",
                                rust_i18n::t!("api_models.edit_alias").into_owned(),
                            )
                            .variant(ButtonVariant::Standard)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                move |this, _event, _window, cx| {
                                    this.start_api_alias_edit(
                                        ApiAliasEditTarget::Model {
                                            hash: hash_for_button.clone(),
                                        },
                                        &hash_for_button,
                                        cx,
                                    );
                                },
                            )),
                        ),
                    );
                }
                api_section = api_section.child(alias_row);

                // The auto-load default toggle needs both an alias and an indexed hash;
                // an unindexed model shows neither control.
                if let Some(alias_text) = row.alias.clone() {
                    let hash_for_default = hash.clone();
                    let default_label = if row.is_auto_default {
                        rust_i18n::t!("api_models.clear_default").into_owned()
                    } else {
                        rust_i18n::t!("api_models.set_default").into_owned()
                    };
                    let is_default = row.is_auto_default;
                    api_section = api_section.child(
                        div().flex_shrink_0().child(
                            Button::new("btn-ws-auto-default", default_label)
                                .variant(if is_default {
                                    ButtonVariant::Primary
                                } else {
                                    ButtonVariant::Standard
                                })
                                .size(ButtonSize::Small)
                                .on_click(cx.listener(move |this, _event, _window, cx| {
                                    this.toggle_api_auto_default(
                                        &alias_text,
                                        &hash_for_default,
                                        is_default,
                                        cx,
                                    );
                                })),
                        ),
                    );
                }
            }
        }

        // Last successful chat timestamp (indexed models only), mirroring the API panel info.
        if row.hash.is_some() {
            let status_line = if row.last_success_unix_ms == 0 {
                rust_i18n::t!("api_models.never_success").into_owned()
            } else {
                rust_i18n::t!("api_models.last_success")
                    .replace("{time}", &format_unix_ms_utc(row.last_success_unix_ms))
            };
            api_section = api_section.child(
                theme::type_caption(div())
                    .whitespace_normal()
                    .child(status_line),
            );
        }

        // Global idle auto-unload controls live here (store semantics are global, not per model).
        let current_minutes = self.api_runtime.idle_unload_minutes();
        let mut unload_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(theme::s_6());
        for minutes in api_models::IDLE_UNLOAD_OPTIONS {
            let label = if minutes == 0 {
                rust_i18n::t!("api_models.unload_off").into_owned()
            } else {
                rust_i18n::t!("api_models.unload_minutes")
                    .replace("{minutes}", &minutes.to_string())
            };
            let selected = current_minutes == minutes;
            unload_row = unload_row.child(
                div().flex_shrink_0().child(
                    Button::new(format!("btn-api-unload-{minutes}"), label)
                        .variant(if selected {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Standard
                        })
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            if let Err(err) = this.api_runtime.set_idle_unload_minutes(minutes) {
                                this.api_notice = Some(err);
                            } else {
                                this.api_notice = None;
                            }
                            cx.notify();
                        })),
                ),
            );
        }
        api_section = api_section.child(setting_row(
            rust_i18n::t!("api_models.unload_label").into_owned(),
            unload_row,
        ));
        if let Some(notice) = &self.api_notice {
            api_section = api_section.child(
                theme::type_detail(div())
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .child(notice.clone()),
            );
        }
        api_section = api_section.child(
            theme::type_caption(div())
                .whitespace_normal()
                .child(rust_i18n::t!("models.alias_hint").into_owned()),
        );

        // --- Launch config section -------------------------------------------------------------
        let preset_names = row.preset_names.clone();
        let default_preset = row.default_preset.clone();
        let mut preset_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(theme::s_6());
        if preset_names.is_empty() {
            preset_row = preset_row.child(
                theme::type_caption(div())
                    .child(rust_i18n::t!("models.preset_unbound").into_owned()),
            );
        }
        for (idx, preset_name) in preset_names.iter().enumerate() {
            let is_default = default_preset
                .as_deref()
                .is_some_and(|current| current.eq_ignore_ascii_case(preset_name));
            let path_for_click = row.path.clone();
            let name_for_default = preset_name.clone();
            preset_row = preset_row.child(
                div().flex_shrink_0().child(
                    Button::new(format!("btn-ws-preset-{idx}"), preset_name.clone())
                        .variant(if is_default {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Standard
                        })
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            this.workspace_apply_preset(
                                &path_for_click,
                                Some(name_for_default.clone()),
                                cx,
                            );
                        })),
                ),
            );
        }
        let mut launch_section = div()
            .flex()
            .flex_col()
            .gap(theme::s_4())
            .w_full()
            .min_w_0()
            .child(
                theme::type_card_heading(div())
                    .child(rust_i18n::t!("models.section_launch").into_owned()),
            )
            .child(setting_row(
                rust_i18n::t!("models.default_preset_label").into_owned(),
                preset_row,
            ));
        if !preset_names.is_empty() {
            launch_section = launch_section.child(
                theme::type_caption(div()).child(
                    rust_i18n::t!("models.presets_count")
                        .replace("{count}", &preset_names.len().to_string()),
                ),
            );
        }
        match &row.bound_config {
            Some(config_path) => {
                launch_section = launch_section.child(
                    theme::type_mono(div())
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .child(config_path.display().to_string()),
                );
            }
            None => {
                launch_section = launch_section.child(
                    theme::type_caption(div())
                        .whitespace_normal()
                        .child(rust_i18n::t!("models.config_missing").into_owned()),
                );
            }
        }

        let path_for_edit = row.path.clone();
        let path_for_new = row.path.clone();
        let path_for_studio = row.path.clone();
        let has_config = row.bound_config.is_some();
        let mut launch_buttons = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(theme::s_6());
        if has_config {
            launch_buttons = launch_buttons.child(
                div().flex_shrink_0().child(
                    Button::new(
                        "btn-ws-edit-config",
                        rust_i18n::t!("models.edit_config").into_owned(),
                    )
                    .variant(ButtonVariant::Standard)
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.open_config_studio(Some(path_for_edit.clone()), false, cx);
                    })),
                ),
            );
        }
        launch_buttons = launch_buttons
            .child(
                div().flex_shrink_0().child(
                    Button::new(
                        "btn-ws-new-config",
                        rust_i18n::t!("models.new_config").into_owned(),
                    )
                    .variant(ButtonVariant::Standard)
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.open_config_studio(Some(path_for_new.clone()), true, cx);
                    })),
                ),
            )
            .child(
                div().flex_shrink_0().child(
                    Button::new(
                        "btn-ws-open-studio",
                        rust_i18n::t!("models.open_studio").into_owned(),
                    )
                    .variant(ButtonVariant::Standard)
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.open_config_studio(Some(path_for_studio.clone()), false, cx);
                    })),
                ),
            );
        launch_section = launch_section.child(launch_buttons);

        // Launch-command preview (read-only) mirrors the Workbench Plan-A command bar.
        let cmd_open = self.models_cmd_open;
        let cmd_label = if cmd_open {
            rust_i18n::t!("models.hide_launch_cmd").into_owned()
        } else {
            rust_i18n::t!("models.view_launch_cmd").into_owned()
        };
        launch_section = launch_section.child(
            div().flex_shrink_0().child(
                Button::new("btn-ws-toggle-cmd", cmd_label)
                    .variant(ButtonVariant::Standard)
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.models_cmd_open = !this.models_cmd_open;
                        cx.notify();
                    })),
            ),
        );
        if cmd_open {
            let preset_args = default_preset.as_deref().and_then(|name| {
                self.presets
                    .find_preset(&row.path, name)
                    .map(|preset| preset.extra_args.clone())
            });
            let internal_port = self.settings.gateway_port.saturating_add(1);
            let command = default_launch_preview_plan_a(
                Some(&row.path),
                row.bound_config.as_deref(),
                preset_args.as_deref(),
                internal_port,
            )
            .unwrap_or_default();
            launch_section = launch_section.child(
                div()
                    .w_full()
                    .min_w_0()
                    .p(theme::s_8())
                    .bg(theme::wash())
                    .border(theme::border_1())
                    .border_color(theme::line())
                    .rounded(theme::r_8())
                    .child(
                        theme::type_mono(div())
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .child(command),
                    ),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap(theme::s_12())
            .w_full()
            .min_w_0()
            .p(theme::s_12())
            .bg(theme::card())
            .border(theme::border_1())
            .border_color(theme::line())
            .rounded(theme::r_8())
            .child(header)
            .child(runtime_section)
            .child(api_section)
            .child(launch_section)
    }

    /// Selects `path` as the launch model and starts the engine through the Workbench path.
    fn workspace_start_model(&mut self, path: &str, cx: &mut Context<Self>) {
        let Some(target) = self.settings.library_models.iter().find_map(|entry| {
            entry
                .eq_ignore_ascii_case(path)
                .then(|| PathBuf::from(entry.as_str()))
        }) else {
            return;
        };
        self.select_model_path(target, cx);
        self.start_engine(cx);
    }

    /// Toggles the pin state of `path` in the persisted settings.
    fn toggle_pin_model(&mut self, path: &str, cx: &mut Context<Self>) {
        if let Some(pos) = self
            .settings
            .pinned_models
            .iter()
            .position(|entry| entry.eq_ignore_ascii_case(path))
        {
            self.settings.pinned_models.remove(pos);
        } else {
            self.settings.pinned_models.push(path.to_owned());
        }
        self.persist_settings();
        cx.notify();
    }

    /// Binds `preset_name` (or clears the binding with `None`) as the model default and
    /// re-selects the model so the launch context follows the new default preset.
    fn workspace_apply_preset(
        &mut self,
        path: &std::path::Path,
        preset_name: Option<String>,
        cx: &mut Context<Self>,
    ) {
        match self.presets.set_model_default(path, preset_name.as_deref()) {
            Ok(()) => self.persist_presets(),
            Err(err) => {
                self.api_notice = Some(err.to_string());
                cx.notify();
                return;
            }
        }
        self.select_model_path(path.to_path_buf(), cx);
    }

    /// Copies the model file path to the clipboard and confirms via the API notice slot.
    fn copy_model_path(&mut self, path: &std::path::Path, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(
            path.to_string_lossy().into_owned(),
        ));
        self.api_notice = Some(rust_i18n::t!("models.path_copied").into_owned());
        cx.notify();
    }
    fn export_logs_to_file(&self) {
        let log_lines = self.supervisor.logs();
        let fallback_log_file = self.supervisor.log_file_path().to_path_buf();
        let initial_dir = fallback_log_file.parent().map(std::path::Path::to_path_buf);
        let title = rust_i18n::t!("logs.export_dialog_title").into_owned();
        let ok_prefix = rust_i18n::t!("logs.exported_notice").into_owned();
        let err_prefix = rust_i18n::t!("logs.export_failed_notice").into_owned();
        let sink = Arc::clone(&self.pending_log_export_notice);

        spawn_save_log_file(title, "basalt-engine.log", initial_dir, move |picked| {
            let Some(dest) = picked else {
                return;
            };
            let result = if log_lines.is_empty() && fallback_log_file.is_file() {
                std::fs::copy(&fallback_log_file, &dest).map(|_| ())
            } else {
                let mut content = log_lines.join("\n");
                if !content.is_empty() {
                    content.push('\n');
                }
                std::fs::write(&dest, content)
            };
            let message = match result {
                Ok(()) => format!("{ok_prefix} {}", dest.display()),
                Err(err) => format!("{err_prefix}: {err}"),
            };
            *sink.lock() = Some(message);
        });
    }

    fn export_monitor_report(&self) {
        let Some(gw) = &self.gateway else {
            return;
        };
        let report = gw.export_report();
        let initial_dir = basalt_platform::paths::data_dir()
            .ok()
            .map(|d| d.join("logs"));
        let title = rust_i18n::t!("monitor.export_dialog_title").into_owned();
        let ok_prefix = rust_i18n::t!("monitor.exported_notice").into_owned();
        let err_prefix = rust_i18n::t!("monitor.export_failed_notice").into_owned();
        let sink = Arc::clone(&self.pending_monitor_export_notice);

        spawn_save_json_file(
            title,
            "basalt-gateway-monitor.json",
            initial_dir,
            move |picked| {
                let Some(dest) = picked else {
                    return;
                };
                let result = serde_json::to_string_pretty(&report)
                    .map_err(|e| std::io::Error::other(e.to_string()))
                    .and_then(|json| std::fs::write(&dest, json));
                let message = match result {
                    Ok(()) => format!("{ok_prefix} {}", dest.display()),
                    Err(err) => format!("{err_prefix}: {err}"),
                };
                *sink.lock() = Some(message);
            },
        );
    }

    fn sync_gateway_metadata(&self, cx: &Context<Self>) {
        let Some(gw) = &self.gateway else {
            return;
        };
        let named_keys: Vec<GatewayKeyEntry> = if self.settings.gateway_require_api_key {
            self.settings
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
        gw.set_named_api_keys(named_keys);

        let config_json = self
            .active_config_path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
        let snapshot = GatewayRuntimeSnapshot {
            gateway_endpoint: self.settings.gateway_endpoint(),
            upstream_port: gw.upstream().map(|u| u.port),
            basalt_exe: self.exe_input.read(cx).text().trim().to_owned(),
            model_path: self
                .selected_model
                .as_ref()
                .map_or_default(|p| p.to_string_lossy().into_owned()),
            launch_args: self.args_input.read(cx).text().trim().to_owned(),
            preset_name: self.active_preset_name.clone(),
            config_path: self
                .active_config_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            config_json,
        };
        gw.set_runtime_snapshot(Some(snapshot));
    }

    fn toggle_api_help(&mut self, cx: &mut Context<Self>) {
        self.api_help_open = !self.api_help_open;
        if self.api_help_open {
            self.api_runtime.spawn_help_refresh();
        }
        cx.notify();
    }

    fn start_api_alias_edit(
        &mut self,
        target: ApiAliasEditTarget,
        hash: &str,
        cx: &mut Context<Self>,
    ) {
        let current = self
            .api_runtime
            .ui_rows()
            .into_iter()
            .find(|row| row.hash == hash)
            .map_or_else(String::new, |row| row.alias);
        self.api_alias_edit = Some(target);
        self.api_alias_input.update(cx, |input, cx| {
            input.set_text(current, cx);
        });
        self.api_notice = None;
        cx.notify();
    }

    fn open_workbench_alias_edit(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.selected_model.as_deref() else {
            return;
        };
        let Some(hash) = self.api_runtime.hash_for_model_path(path) else {
            self.api_notice = Some(rust_i18n::t!("api_models.model_not_indexed").into_owned());
            cx.notify();
            return;
        };
        self.start_api_alias_edit(
            ApiAliasEditTarget::Workbench { hash: hash.clone() },
            &hash,
            cx,
        );
    }

    fn cancel_api_alias_edit(&mut self, cx: &mut Context<Self>) {
        self.api_alias_edit = None;
        self.api_notice = None;
        cx.notify();
    }

    fn save_api_alias(&mut self, hash: &str, cx: &mut Context<Self>) {
        let raw = self.api_alias_input.read(cx).text().trim().to_owned();
        match self.api_runtime.set_model_alias(hash, &raw) {
            Ok(alias) => {
                self.api_alias_edit = None;
                self.api_notice =
                    Some(rust_i18n::t!("api_models.alias_saved").replace("{alias}", &alias));
            }
            Err(err) => {
                self.api_notice = Some(err);
            }
        }
        cx.notify();
    }

    fn toggle_api_auto_default(
        &mut self,
        alias: &str,
        hash: &str,
        currently_default: bool,
        cx: &mut Context<Self>,
    ) {
        let result = if currently_default {
            self.api_runtime.set_auto_default(alias, None)
        } else {
            self.api_runtime.set_auto_default(alias, Some(hash))
        };
        match result {
            Ok(()) => {
                self.api_notice = None;
            }
            Err(err) => {
                self.api_notice = Some(err);
            }
        }
        cx.notify();
    }

    fn render_workbench_alias_row(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let model_path = self.selected_model.as_ref()?;
        let hash = self.api_runtime.hash_for_model_path(model_path);
        let alias = self.api_runtime.alias_for_model_path(model_path);
        let mut row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .w_full()
            .min_w_0()
            .gap(theme::s_8())
            .child(
                theme::type_detail(div())
                    .child(rust_i18n::t!("api_models.workbench_alias_label").into_owned()),
            )
            .child(theme::type_mono(div()).child(alias.unwrap_or_else(|| "-".to_owned())));
        match hash {
            None => {
                row = row.child(
                    theme::type_caption(div())
                        .child(rust_i18n::t!("api_models.model_indexing").into_owned()),
                );
            }
            Some(hash) => {
                let editing = matches!(
                    &self.api_alias_edit,
                    Some(ApiAliasEditTarget::Workbench { hash: active }) if *active == hash
                );
                if editing {
                    let hash_for_save = hash;
                    row = row
                        .child(div().flex_1().min_w_0().child(self.api_alias_input.clone()))
                        .child(
                            div().flex_shrink_0().child(
                                Button::new(
                                    "btn-wb-alias-save",
                                    rust_i18n::t!("api_models.save_alias").into_owned(),
                                )
                                .variant(ButtonVariant::Primary)
                                .size(ButtonSize::Small)
                                .on_click(cx.listener(
                                    move |this, _event, _window, cx| {
                                        this.save_api_alias(&hash_for_save, cx);
                                    },
                                )),
                            ),
                        )
                        .child(
                            div().flex_shrink_0().child(
                                Button::new(
                                    "btn-wb-alias-cancel",
                                    rust_i18n::t!("api_models.cancel").into_owned(),
                                )
                                .variant(ButtonVariant::Subtle)
                                .size(ButtonSize::Small)
                                .on_click(cx.listener(
                                    |this, _event, _window, cx| {
                                        this.cancel_api_alias_edit(cx);
                                    },
                                )),
                            ),
                        );
                } else {
                    row = row.child(
                        div().flex_shrink_0().child(
                            Button::new(
                                "btn-wb-alias-edit",
                                rust_i18n::t!("api_models.edit_alias").into_owned(),
                            )
                            .variant(ButtonVariant::Standard)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    this.open_workbench_alias_edit(cx);
                                },
                            )),
                        ),
                    );
                }
            }
        }
        Some(row)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "renders the live /v1/models output and per-alias default versus actual model details"
    )]
    fn render_api_help_card(&self, cx: &mut Context<Self>) -> Card {
        let snapshot = self.api_runtime.help_snapshot();
        let mut card = Card::new()
            .heading(rust_i18n::t!("api_models.help_title").into_owned())
            .description(rust_i18n::t!("api_models.help_desc").into_owned())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(theme::s_8())
                    .w_full()
                    .child(
                        theme::type_detail(div()).child(
                            rust_i18n::t!("api_models.help_state")
                                .replace("{state}", &api_state_label(&snapshot.state_label)),
                        ),
                    )
                    .child(
                        div().flex_shrink_0().child(
                            Button::new(
                                "btn-api-help-close",
                                rust_i18n::t!("api_models.help_close").into_owned(),
                            )
                            .variant(ButtonVariant::Standard)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    this.api_help_open = false;
                                    cx.notify();
                                },
                            )),
                        ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_4())
                    .w_full()
                    .min_w_0()
                    .child(
                        theme::type_detail(div())
                            .child(rust_i18n::t!("api_models.help_models_json").into_owned()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme::s_2())
                            .w_full()
                            .min_w_0()
                            .p(theme::s_8())
                            .bg(theme::wash())
                            .border(theme::border_1())
                            .border_color(theme::line())
                            .rounded(theme::r_8())
                            .children(
                                snapshot
                                    .models_json
                                    .clone()
                                    .unwrap_or_else(|| {
                                        rust_i18n::t!("api_models.help_models_refreshing")
                                            .into_owned()
                                    })
                                    .lines()
                                    .map(|line| {
                                        theme::type_mono(div())
                                            .w_full()
                                            .min_w_0()
                                            .whitespace_normal()
                                            .child(line.to_owned())
                                    }),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_6())
                    .w_full()
                    .min_w_0()
                    .child(
                        theme::type_detail(div())
                            .child(rust_i18n::t!("api_models.help_alias_section").into_owned()),
                    ),
            );

        if snapshot.aliases.is_empty() {
            card = card.child(
                theme::type_detail(div())
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .child(rust_i18n::t!("api_models.help_alias_empty").into_owned()),
            );
        }

        for row in snapshot.aliases {
            let default_text = match &row.default_model {
                Some(model) => format_model_summary(model),
                None => rust_i18n::t!("api_models.help_none").into_owned(),
            };
            let actual_text = match &row.actual_model {
                Some(model) => format_model_summary(model),
                None => rust_i18n::t!("api_models.help_not_running").into_owned(),
            };
            let mut row_el = div()
                .flex()
                .flex_col()
                .gap(theme::s_2())
                .w_full()
                .min_w_0()
                .p(theme::s_8())
                .bg(theme::wash())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_8())
                .child(theme::type_dense(div()).child(format!(
                    "{}  ·  {}",
                    row.alias,
                    api_state_label(&row.actual_state)
                )))
                .child(theme::type_detail(div()).child(format!(
                    "{}{}",
                    rust_i18n::t!("api_models.help_default_model"),
                    default_text
                )))
                .child(
                    theme::type_mono(div())
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .child(format!(
                            "{}{}",
                            rust_i18n::t!("api_models.help_using_config"),
                            if row.default_config.is_empty() {
                                rust_i18n::t!("api_models.help_none").into_owned()
                            } else {
                                row.default_config
                            }
                        )),
                )
                .child(theme::type_detail(div()).child(format!(
                    "{}{}",
                    rust_i18n::t!("api_models.help_actual_model"),
                    actual_text
                )));
            if !row.actual_config.is_empty() {
                row_el = row_el.child(
                    theme::type_mono(div())
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .child(format!(
                            "{}{}",
                            rust_i18n::t!("api_models.help_actual_config"),
                            row.actual_config
                        )),
                );
            }
            card = card.child(row_el);
        }
        card
    }

    fn reveal_log_file(&self) {
        reveal_in_file_manager(self.supervisor.log_file_path().to_path_buf());
    }

    #[expect(clippy::too_many_lines, reason = "composed GPUI settings page")]
    fn render_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme_options = [
            (ThemeMode::Light, "settings.theme_light", "seg-theme-light"),
            (ThemeMode::Dark, "settings.theme_dark", "seg-theme-dark"),
            (
                ThemeMode::Charcoal,
                "settings.theme_charcoal",
                "seg-theme-charcoal",
            ),
        ];

        let theme_segment =
            segmented_track().children(theme_options.into_iter().map(|(mode, label_key, id)| {
                let selected = self.settings.theme == mode;
                SegmentOption::new(id, rust_i18n::t!(label_key).into_owned(), selected).on_click(
                    cx.listener(move |this, _event, _window, cx| {
                        this.set_theme(mode, cx);
                    }),
                )
            }));

        let lang_options = [
            (Language::ZhCn, "settings.lang_zh", "seg-lang-zh"),
            (Language::En, "settings.lang_en", "seg-lang-en"),
        ];

        let lang_segment =
            segmented_track().children(lang_options.into_iter().map(|(lang, label_key, id)| {
                let selected = self.settings.language == lang;
                SegmentOption::new(id, rust_i18n::t!(label_key).into_owned(), selected).on_click(
                    cx.listener(move |this, _event, _window, cx| {
                        this.set_language(lang, cx);
                    }),
                )
            }));

        let appearance_card = Card::new()
            .heading(rust_i18n::t!("settings.appearance_title").into_owned())
            .description(rust_i18n::t!("settings.appearance_desc").into_owned())
            .child(setting_row(
                rust_i18n::t!("settings.theme_label").into_owned(),
                theme_segment,
            ))
            .child(setting_row(
                rust_i18n::t!("settings.language_label").into_owned(),
                lang_segment,
            ));

        // --- Gateway card: live endpoint, host presets, bind host/port, apply & restart -----
        let host_presets = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(theme::s_6())
            .child(
                div().flex_shrink_0().child(
                    Button::new(
                        "btn-gateway-host-local",
                        rust_i18n::t!("settings.gateway_host_local").into_owned(),
                    )
                    .variant(ButtonVariant::Standard)
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.set_gateway_host_preset("127.0.0.1", cx);
                    })),
                ),
            )
            .child(
                div().flex_shrink_0().child(
                    Button::new(
                        "btn-gateway-host-lan",
                        rust_i18n::t!("settings.gateway_host_lan").into_owned(),
                    )
                    .variant(ButtonVariant::Standard)
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.set_gateway_host_preset("0.0.0.0", cx);
                    })),
                ),
            );

        let bind_row = div()
            .flex()
            .flex_row()
            .items_center()
            .w_full()
            .min_w_0()
            .gap(theme::s_8())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(self.gateway_host_input.clone()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(self.gateway_port_input.clone()),
            )
            .child(
                div().flex_shrink_0().child(
                    Button::new(
                        "btn-gateway-apply",
                        rust_i18n::t!("settings.gateway_apply").into_owned(),
                    )
                    .variant(ButtonVariant::Primary)
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.apply_gateway_settings(cx);
                    })),
                ),
            );

        let internal_port = self.settings.gateway_port.saturating_add(1);
        let gateway_arch_hint = rust_i18n::t!("settings.gateway_arch_hint")
            .replace("{port}", &internal_port.to_string());

        let mut gateway_card = Card::new()
            .heading(rust_i18n::t!("settings.gateway_title").into_owned())
            .description(rust_i18n::t!("settings.gateway_desc").into_owned())
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .p(theme::s_8())
                    .bg(theme::wash())
                    .border(theme::border_1())
                    .border_color(theme::line())
                    .rounded(theme::r_8())
                    .child(
                        theme::type_caption(div())
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .child(gateway_arch_hint),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_4())
                    .child(
                        theme::type_detail(div())
                            .child(rust_i18n::t!("settings.gateway_endpoint_label").into_owned()),
                    )
                    .child(theme::type_mono(div()).child(self.preferred_display_endpoint())),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_4())
                    .child(
                        theme::type_detail(div())
                            .child(rust_i18n::t!("settings.gateway_host_label").into_owned()),
                    )
                    .child(host_presets),
            )
            .child(bind_row);

        if let Some(notice) = &self.settings_notice {
            gateway_card = gateway_card.child(theme::type_detail(div()).child(notice.clone()));
        }
        gateway_card = gateway_card.child(monitor::render_connect_card_for_settings(self, cx));

        // --- API key access control card ---------------------------------------------------
        let create_row = div()
            .flex()
            .flex_row()
            .items_center()
            .w_full()
            .min_w_0()
            .gap(theme::s_8())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(self.api_key_name_input.clone()),
            )
            .child(
                div().flex_shrink_0().child(
                    Button::new(
                        "btn-apikey-create",
                        rust_i18n::t!("settings.apikey_create").into_owned(),
                    )
                    .variant(ButtonVariant::Primary)
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.create_api_key(cx);
                    })),
                ),
            );

        let auth_mode_segment = segmented_track()
            .child(
                SegmentOption::new(
                    "seg-auth-open",
                    rust_i18n::t!("settings.apikey_mode_open").into_owned(),
                    !self.settings.gateway_require_api_key,
                )
                .on_click(cx.listener(|this, _event, _window, cx| {
                    if this.settings.gateway_require_api_key {
                        this.settings.gateway_require_api_key = false;
                        this.sync_gateway_keys(cx);
                    }
                })),
            )
            .child(
                SegmentOption::new(
                    "seg-auth-required",
                    rust_i18n::t!("settings.apikey_mode_required").into_owned(),
                    self.settings.gateway_require_api_key,
                )
                .on_click(cx.listener(|this, _event, _window, cx| {
                    if !this.settings.gateway_require_api_key {
                        this.settings.gateway_require_api_key = true;
                        this.sync_gateway_keys(cx);
                    }
                })),
            );

        let mut apikey_card = Card::new()
            .heading(rust_i18n::t!("settings.apikey_title").into_owned())
            .description(rust_i18n::t!("settings.apikey_desc").into_owned())
            .child(setting_row(
                rust_i18n::t!("settings.apikey_mode_label").into_owned(),
                auth_mode_segment,
            ))
            .child(create_row);

        if self.settings.gateway_api_keys.is_empty() {
            apikey_card = apikey_card.child(
                theme::type_dense(div()).child(rust_i18n::t!("settings.apikey_empty").into_owned()),
            );
        } else {
            for (idx, entry) in self.settings.gateway_api_keys.iter().enumerate() {
                let key_id = entry.id.clone();
                let key_id_del = entry.id.clone();
                let raw_key = entry.key.clone();
                let enabled = entry.enabled;
                let label = format!("{}  ·  {}", entry.name, entry.masked_key());

                let left = div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .gap(theme::s_2())
                    .child(theme::type_dense(div()).child(label));

                let right = div()
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme::s_6())
                    .child(
                        Button::new(
                            format!("btn-apikey-copy-{idx}"),
                            rust_i18n::t!("settings.apikey_copy").into_owned(),
                        )
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.copy_api_key(raw_key.clone(), cx);
                            },
                        )),
                    )
                    .child(
                        Button::new(
                            format!("btn-apikey-toggle-{idx}"),
                            if enabled {
                                rust_i18n::t!("settings.apikey_disable").into_owned()
                            } else {
                                rust_i18n::t!("settings.apikey_enable").into_owned()
                            },
                        )
                        .variant(if enabled {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Standard
                        })
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.toggle_api_key(&key_id, cx);
                            },
                        )),
                    )
                    .child(
                        Button::new(
                            format!("btn-apikey-delete-{idx}"),
                            rust_i18n::t!("settings.apikey_delete").into_owned(),
                        )
                        .variant(ButtonVariant::Danger)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.delete_api_key(&key_id_del, cx);
                            },
                        )),
                    );

                apikey_card = apikey_card.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(theme::s_8())
                        .w_full()
                        .min_w_0()
                        .child(left)
                        .child(right),
                );
            }
        }

        let mirror_track = segmented_track()
            .child(
                SegmentOption::new(
                    "mirror-tsinghua",
                    rust_i18n::t!("settings.pypi_tsinghua").into_owned(),
                    self.settings.pypi_mirror == PypiMirror::Tsinghua,
                )
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.set_pypi_mirror(PypiMirror::Tsinghua, cx);
                })),
            )
            .child(
                SegmentOption::new(
                    "mirror-ustc",
                    rust_i18n::t!("settings.pypi_ustc").into_owned(),
                    self.settings.pypi_mirror == PypiMirror::Ustc,
                )
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.set_pypi_mirror(PypiMirror::Ustc, cx);
                })),
            )
            .child(
                SegmentOption::new(
                    "mirror-official",
                    rust_i18n::t!("settings.pypi_official").into_owned(),
                    self.settings.pypi_mirror == PypiMirror::Official,
                )
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.set_pypi_mirror(PypiMirror::Official, cx);
                })),
            );

        let bundled_uv = basalt_platform::paths::bundled_uv_exe().ok();
        let uv_status_line =
            match resolve_uv(self.settings.uv_exe_path.as_deref(), bundled_uv.as_deref()) {
                Some(loc) => {
                    let prefix = match loc.source {
                        UvSource::UserConfigured => {
                            rust_i18n::t!("settings.uv_detected_user").into_owned()
                        }
                        UvSource::SystemPath => {
                            rust_i18n::t!("settings.uv_detected_path").into_owned()
                        }
                        UvSource::BundledTools => {
                            rust_i18n::t!("settings.uv_detected_bundled").into_owned()
                        }
                    };
                    format!("{prefix}  ·  {}", loc.path.display())
                }
                None => rust_i18n::t!("settings.uv_not_found").into_owned(),
            };

        let python_card = Card::new()
            .heading(rust_i18n::t!("settings.python_title").into_owned())
            .description(rust_i18n::t!("settings.python_desc").into_owned())
            .child(setting_row(
                rust_i18n::t!("settings.pypi_mirror_label").into_owned(),
                mirror_track,
            ))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_4())
                    .child(
                        theme::type_detail(div())
                            .child(rust_i18n::t!("settings.uv_path_label").into_owned()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .w_full()
                            .min_w_0()
                            .gap(theme::s_8())
                            .child(div().flex_1().min_w_0().child(self.uv_path_input.clone()))
                            .child(
                                div().flex_shrink_0().child(
                                    Button::new(
                                        "btn-pick-uv-exe",
                                        rust_i18n::t!("settings.uv_pick_file").into_owned(),
                                    )
                                    .variant(ButtonVariant::Standard)
                                    .size(ButtonSize::Small)
                                    .on_click(cx.listener(
                                        |this, _event, _window, cx| {
                                            this.pick_uv_exe(cx);
                                        },
                                    )),
                                ),
                            )
                            .child(
                                div().flex_shrink_0().child(
                                    Button::new(
                                        "btn-save-uv-path",
                                        rust_i18n::t!("settings.uv_save").into_owned(),
                                    )
                                    .variant(ButtonVariant::Primary)
                                    .size(ButtonSize::Small)
                                    .on_click(cx.listener(
                                        |this, _event, _window, cx| {
                                            this.save_uv_path(cx);
                                        },
                                    )),
                                ),
                            ),
                    )
                    .child(theme::type_mono(div()).child(uv_status_line)),
            );

        let startup_segment = segmented_track()
            .child(
                SegmentOption::new(
                    "seg-startup-on",
                    rust_i18n::t!("settings.toggle_on").into_owned(),
                    self.settings.launch_at_startup,
                )
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.set_startup_enabled(true, cx);
                })),
            )
            .child(
                SegmentOption::new(
                    "seg-startup-off",
                    rust_i18n::t!("settings.toggle_off").into_owned(),
                    !self.settings.launch_at_startup,
                )
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.set_startup_enabled(false, cx);
                })),
            );

        let tray_segment = segmented_track()
            .child(
                SegmentOption::new(
                    "seg-tray-on",
                    rust_i18n::t!("settings.toggle_on").into_owned(),
                    self.settings.minimize_to_tray_on_close,
                )
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.set_close_to_tray(true, cx);
                })),
            )
            .child(
                SegmentOption::new(
                    "seg-tray-off",
                    rust_i18n::t!("settings.toggle_off").into_owned(),
                    !self.settings.minimize_to_tray_on_close,
                )
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.set_close_to_tray(false, cx);
                })),
            );

        let desktop_card = Card::new()
            .heading(rust_i18n::t!("settings.desktop_title").into_owned())
            .description(rust_i18n::t!("settings.desktop_desc").into_owned())
            .child(setting_row(
                rust_i18n::t!("settings.startup_label").into_owned(),
                startup_segment,
            ))
            .child(setting_row(
                rust_i18n::t!("settings.close_to_tray_label").into_owned(),
                tray_segment,
            ));

        let exe_for_layout = self.active_basalt_exe_path(cx);
        let basalt_installed = exe_for_layout
            .as_deref()
            .is_some_and(std::path::Path::exists);
        let current_ver = if basalt_installed {
            self.current_basalt_version(cx)
                .unwrap_or_else(|| rust_i18n::t!("updater.unknown_version").into_owned())
        } else {
            rust_i18n::t!("updater.not_installed_label").into_owned()
        };
        let fallback_engines =
            basalt_platform::paths::engines_dir().unwrap_or_else(|_| PathBuf::from("data/engines"));
        let layout = detect_update_layout(
            exe_for_layout.as_deref().filter(|p| p.exists()),
            &fallback_engines,
        );
        let layout_desc = match &layout {
            UpdateLayout::VersionedSibling { parent_dir, .. } => format!(
                "{} ({})",
                rust_i18n::t!("updater.layout_sibling"),
                parent_dir.display()
            ),
            UpdateLayout::InPlaceOverwrite { root_dir } => format!(
                "{} ({})",
                rust_i18n::t!("updater.layout_inplace"),
                root_dir.display()
            ),
            UpdateLayout::PortableManaged { engines_dir } => format!(
                "{} ({})",
                if basalt_installed {
                    rust_i18n::t!("updater.layout_portable")
                } else {
                    rust_i18n::t!("updater.layout_fresh_install")
                },
                engines_dir.display()
            ),
        };

        let (latest_line, can_install, check_fallback_reason) = if self.update_installing {
            let stage_key = match self.update_stage.as_deref() {
                Some("verifying") => "updater.stage_verifying",
                Some("extracting") => "updater.stage_extracting",
                Some("installing") => "updater.stage_installing",
                _ => "updater.stage_downloading",
            };
            (rust_i18n::t!(stage_key).into_owned(), false, None)
        } else if self.update_checking {
            (rust_i18n::t!("updater.checking").into_owned(), false, None)
        } else {
            match &self.update_check {
                Some(Ok(res)) => {
                    let size_mb = res.latest.asset_size as f64 / (1024.0 * 1024.0);
                    let status = if !basalt_installed || res.update_available {
                        format!(
                            "{}: {} ({:.1} MB · {})",
                            rust_i18n::t!("updater.new_available"),
                            res.latest.tag_name,
                            size_mb,
                            res.latest.transport.label()
                        )
                    } else {
                        format!(
                            "{}: {} ({})",
                            rust_i18n::t!("updater.up_to_date"),
                            res.latest.tag_name,
                            res.latest.transport.label()
                        )
                    };
                    let can_install = !basalt_installed || res.update_available;
                    (status, can_install, res.fallback_reason.clone())
                }
                Some(Err(err)) => (
                    format!("{}: {err}", rust_i18n::t!("updater.check_failed")),
                    false,
                    None,
                ),
                None => (
                    rust_i18n::t!("updater.not_checked").into_owned(),
                    false,
                    None,
                ),
            }
        };

        let install_btn_label = if basalt_installed {
            rust_i18n::t!("updater.install_action").into_owned()
        } else {
            rust_i18n::t!("updater.fresh_install_action").into_owned()
        };

        let exe_path_row = div()
            .flex()
            .flex_col()
            .gap(theme::s_4())
            .child(
                theme::type_detail(div()).child(rust_i18n::t!("launcher.exe_label").into_owned()),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .gap(theme::s_8())
                    .child(div().flex_1().min_w_0().child(self.exe_input.clone()))
                    .child(
                        div().flex_shrink_0().child(
                            Button::new(
                                "btn-settings-pick-exe-folder",
                                rust_i18n::t!("launcher.pick_folder").into_owned(),
                            )
                            .variant(ButtonVariant::Standard)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    this.pick_exe_folder(cx);
                                },
                            )),
                        ),
                    )
                    .child(
                        div().flex_shrink_0().child(
                            Button::new(
                                "btn-settings-save-exe-path",
                                rust_i18n::t!("settings.uv_save").into_owned(),
                            )
                            .variant(ButtonVariant::Standard)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    this.save_basalt_exe_path(cx);
                                },
                            )),
                        ),
                    ),
            );

        let mut updater_card = Card::new()
            .heading(rust_i18n::t!("updater.title").into_owned())
            .description(rust_i18n::t!("updater.desc").into_owned())
            .child(exe_path_row)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_4())
                    .child(theme::type_mono(div()).child(format!(
                        "{}: {current_ver}  ·  {latest_line}",
                        rust_i18n::t!("updater.current_label")
                    )))
                    .child(
                        theme::type_caption(div())
                            .text_color(theme::text_muted())
                            .child(layout_desc),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme::s_8())
                    .child(
                        Button::new(
                            "btn-check-basalt-update",
                            rust_i18n::t!("updater.check_action").into_owned(),
                        )
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .disabled(self.update_checking || self.update_installing)
                        .on_click(cx.listener(|this, _ev, _w, cx| {
                            this.check_basalt_update(cx);
                        })),
                    )
                    .child(
                        Button::new("btn-install-basalt-update", install_btn_label)
                            .variant(ButtonVariant::Primary)
                            .size(ButtonSize::Small)
                            .disabled(!can_install || self.update_installing)
                            .on_click(cx.listener(|this, _ev, _w, cx| {
                                this.install_basalt_update(cx);
                            })),
                    ),
            );
        if let Some(reason) = check_fallback_reason {
            updater_card = updater_card.child(
                theme::type_caption(div())
                    .text_color(theme::signal())
                    .child(reason),
            );
        }
        if let Some(note) = &self.update_notice {
            updater_card = updater_card.child(theme::type_detail(div()).child(note.clone()));
        }

        let mirrors_toolchain_card = self.render_mirrors_and_toolchain_card(cx);

        let app_version = APP_VERSION;
        let (app_update_status, app_can_install) = if self.app_update_installing {
            let stage_key = match self.app_update_stage.as_deref() {
                Some("verifying") => "settings.app_update_verifying",
                Some("extracting") => "settings.app_update_extracting",
                _ => "settings.app_update_downloading",
            };
            (rust_i18n::t!(stage_key).into_owned(), false)
        } else if self.app_update_checking {
            (
                rust_i18n::t!("settings.app_update_checking").into_owned(),
                false,
            )
        } else {
            match &self.app_update_check {
                Some(Ok(res)) => {
                    if res.update_available {
                        (
                            format!(
                                "{}: {} ({})",
                                rust_i18n::t!("settings.app_update_new_available"),
                                res.latest.tag_name,
                                res.latest.transport.label()
                            ),
                            true,
                        )
                    } else {
                        (
                            format!(
                                "{}: {}",
                                rust_i18n::t!("settings.app_update_up_to_date"),
                                res.latest.tag_name
                            ),
                            false,
                        )
                    }
                }
                Some(Err(err)) => (
                    format!(
                        "{}: {err}",
                        rust_i18n::t!("settings.app_update_check_failed")
                    ),
                    false,
                ),
                None => (
                    rust_i18n::t!("settings.app_update_not_checked").into_owned(),
                    false,
                ),
            }
        };
        let app_auto_check_segment = segmented_track()
            .child(
                SegmentOption::new(
                    "seg-app-auto-check-on",
                    rust_i18n::t!("settings.toggle_on").into_owned(),
                    self.settings.app_auto_check_updates,
                )
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.set_app_auto_check(true, cx);
                })),
            )
            .child(
                SegmentOption::new(
                    "seg-app-auto-check-off",
                    rust_i18n::t!("settings.toggle_off").into_owned(),
                    !self.settings.app_auto_check_updates,
                )
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.set_app_auto_check(false, cx);
                })),
            );
        let app_auto_update_segment = segmented_track()
            .child(
                SegmentOption::new(
                    "seg-app-auto-update-on",
                    rust_i18n::t!("settings.toggle_on").into_owned(),
                    self.settings.app_auto_update,
                )
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.set_app_auto_update(true, cx);
                })),
            )
            .child(
                SegmentOption::new(
                    "seg-app-auto-update-off",
                    rust_i18n::t!("settings.toggle_off").into_owned(),
                    !self.settings.app_auto_update,
                )
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.set_app_auto_update(false, cx);
                })),
            );
        let mut app_update_card = Card::new()
            .heading(rust_i18n::t!("settings.app_update_title").into_owned())
            .description(rust_i18n::t!("settings.app_update_desc").into_owned())
            .child(theme::type_mono(div()).child(format!(
                "{}: v{app_version}  ·  {app_update_status}",
                rust_i18n::t!("settings.app_update_current")
            )))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(theme::s_8())
                    .child(
                        Button::new(
                            "btn-check-app-update",
                            rust_i18n::t!("settings.app_update_check_action").into_owned(),
                        )
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .disabled(self.app_update_checking || self.app_update_installing)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.check_app_update(cx, false);
                            },
                        )),
                    )
                    .child(
                        Button::new(
                            "btn-install-app-update",
                            rust_i18n::t!("settings.app_update_install_action").into_owned(),
                        )
                        .variant(ButtonVariant::Primary)
                        .size(ButtonSize::Small)
                        .disabled(!app_can_install || self.app_update_installing)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.install_app_update(cx);
                            },
                        )),
                    )
                    .child(
                        Button::new(
                            "btn-open-app-releases",
                            rust_i18n::t!("settings.app_update_open_release").into_owned(),
                        )
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            |_this, _event, _window, _cx| {
                                open_url_in_browser(APP_RELEASES_LATEST_URL);
                            },
                        )),
                    ),
            )
            .child(setting_row(
                rust_i18n::t!("settings.app_update_auto_check_label").into_owned(),
                app_auto_check_segment,
            ))
            .child(setting_row(
                rust_i18n::t!("settings.app_update_auto_install_label").into_owned(),
                app_auto_update_segment,
            ))
            .child(
                theme::type_caption(div())
                    .text_color(theme::text_muted())
                    .child(rust_i18n::t!("settings.app_update_release_hint").into_owned()),
            );
        if let Some(reason) = self
            .app_update_check
            .as_ref()
            .and_then(|res| res.as_ref().ok())
            .and_then(|res| res.fallback_reason.clone())
        {
            app_update_card = app_update_card.child(
                theme::type_caption(div())
                    .text_color(theme::signal())
                    .child(reason),
            );
        }
        if let Some(note) = &self.app_update_notice {
            app_update_card = app_update_card.child(theme::type_detail(div()).child(note.clone()));
        }
        let about_card = Card::new()
            .heading(rust_i18n::t!("settings.about_title").into_owned())
            .description(rust_i18n::t!("settings.about_desc").into_owned())
            .child(setting_row(
                rust_i18n::t!("settings.about_version_label").into_owned(),
                theme::type_mono(div()).child(format!("v{app_version}")),
            ))
            .child(setting_row(
                rust_i18n::t!("settings.about_project_label").into_owned(),
                Button::new(
                    "btn-about-project",
                    rust_i18n::t!("settings.about_open_project").into_owned(),
                )
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Small)
                .on_click(cx.listener(|_this, _event, _window, _cx| {
                    open_url_in_browser(APP_PROJECT_URL);
                })),
            ))
            .child(setting_row(
                rust_i18n::t!("settings.about_releases_label").into_owned(),
                Button::new(
                    "btn-about-releases",
                    rust_i18n::t!("settings.about_open_releases").into_owned(),
                )
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Small)
                .on_click(cx.listener(|_this, _event, _window, _cx| {
                    open_url_in_browser(APP_RELEASES_LATEST_URL);
                })),
            ))
            .child(
                theme::type_caption(div())
                    .text_color(theme::text_muted())
                    .child(rust_i18n::t!("settings.about_license").into_owned()),
            );

        div()
            .flex()
            .flex_col()
            .gap(theme::s_20())
            .child(
                theme::type_page_title(div()).child(rust_i18n::t!("settings.title").into_owned()),
            )
            .child(appearance_card)
            .child(desktop_card)
            .child(updater_card)
            .child(app_update_card)
            .child(mirrors_toolchain_card)
            .child(gateway_card)
            .child(apikey_card)
            .child(python_card)
            .child(about_card)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "composes GitHub mirror switcher, CLI toolchain status rows, and fallback plan summary"
    )]
    fn render_mirrors_and_toolchain_card(&self, cx: &mut Context<Self>) -> Card {
        let gh_prefer_segment = segmented_track()
            .child(
                SegmentOption::new(
                    "seg-gh-prefer-on",
                    rust_i18n::t!("settings.toggle_on").into_owned(),
                    self.settings.github_prefer_gh_cli,
                )
                .on_click(cx.listener(|this, _ev, _w, cx| {
                    this.set_github_prefer_gh(true, cx);
                })),
            )
            .child(
                SegmentOption::new(
                    "seg-gh-prefer-off",
                    rust_i18n::t!("settings.toggle_off").into_owned(),
                    !self.settings.github_prefer_gh_cli,
                )
                .on_click(cx.listener(|this, _ev, _w, cx| {
                    this.set_github_prefer_gh(false, cx);
                })),
            );

        let gh_mirror_segment = segmented_track()
            .child(
                SegmentOption::new(
                    "seg-gh-mirror-proxy",
                    "gh-proxy.com",
                    self.settings.github_mirror == GithubMirror::GhProxy,
                )
                .on_click(cx.listener(|this, _ev, _w, cx| {
                    this.set_github_mirror(GithubMirror::GhProxy, cx);
                })),
            )
            .child(
                SegmentOption::new(
                    "seg-gh-mirror-direct",
                    rust_i18n::t!("settings.github_direct").into_owned(),
                    self.settings.github_mirror == GithubMirror::Direct,
                )
                .on_click(cx.listener(|this, _ev, _w, cx| {
                    this.set_github_mirror(GithubMirror::Direct, cx);
                })),
            )
            .child(
                SegmentOption::new(
                    "seg-gh-mirror-custom",
                    rust_i18n::t!("settings.github_custom").into_owned(),
                    self.settings.github_mirror == GithubMirror::Custom,
                )
                .on_click(cx.listener(|this, _ev, _w, cx| {
                    this.set_github_mirror(GithubMirror::Custom, cx);
                })),
            );

        let mut card = Card::new()
            .heading(rust_i18n::t!("toolchain.title").into_owned())
            .description(rust_i18n::t!("toolchain.desc").into_owned())
            .child(setting_row(
                rust_i18n::t!("settings.github_prefer_gh").into_owned(),
                gh_prefer_segment,
            ))
            .child(setting_row(
                rust_i18n::t!("settings.github_mirror_label").into_owned(),
                gh_mirror_segment,
            ));

        if self.settings.github_mirror == GithubMirror::Custom {
            card = card.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme::s_8())
                    .w_full()
                    .min_w_0()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.github_mirror_input.clone()),
                    )
                    .child(
                        Button::new(
                            "btn-save-gh-mirror",
                            rust_i18n::t!("settings.uv_save").into_owned(),
                        )
                        .variant(ButtonVariant::Primary)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(|this, _ev, _w, cx| {
                            this.save_github_custom_mirror(cx);
                        })),
                    ),
            );
        }

        let download_dir_block = div()
            .flex()
            .flex_col()
            .gap(theme::s_4())
            .pt(theme::s_8())
            .border_t(theme::border_1())
            .border_color(theme::line())
            .child(
                theme::type_detail(div())
                    .child(rust_i18n::t!("toolchain.download_dir_label").into_owned()),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .gap(theme::s_8())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.models_download_dir_input.clone()),
                    )
                    .child(
                        div().flex_shrink_0().child(
                            Button::new(
                                "btn-pick-dl-dir",
                                rust_i18n::t!("models.pick_folder").into_owned(),
                            )
                            .variant(ButtonVariant::Standard)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                |this, _ev, _w, cx| {
                                    this.pick_models_download_folder(cx);
                                },
                            )),
                        ),
                    )
                    .child(
                        div().flex_shrink_0().child(
                            Button::new(
                                "btn-save-dl-dir",
                                rust_i18n::t!("settings.uv_save").into_owned(),
                            )
                            .variant(ButtonVariant::Primary)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                |this, _ev, _w, cx| {
                                    this.save_models_download_dir(cx);
                                },
                            )),
                        ),
                    ),
            )
            .child(
                theme::type_caption(div())
                    .text_color(theme::text_muted())
                    .child(rust_i18n::t!("toolchain.download_dir_hint").into_owned()),
            );
        card = card.child(download_dir_block);

        let ordered_sources = self.settings.normalized_download_sources();
        let total_sources = ordered_sources.len();
        let mut priority_list = div()
            .flex()
            .flex_col()
            .gap(theme::s_6())
            .pt(theme::s_8())
            .border_t(theme::border_1())
            .border_color(theme::line())
            .child(
                theme::type_detail(div())
                    .child(rust_i18n::t!("toolchain.priority_title").into_owned()),
            )
            .child(
                theme::type_caption(div())
                    .text_color(theme::text_muted())
                    .child(rust_i18n::t!("toolchain.priority_hint").into_owned()),
            );

        for (idx, entry) in ordered_sources.into_iter().enumerate() {
            let src = entry.source;
            let (label, hint) = download_source_meta(src);
            let plan_line = self.toolchain_report.as_ref().map(|report| {
                let plan = plan_model_download(src, report);
                match plan.fallback_reason {
                    Some(reason) => format!("{}（{reason}）", plan.runner),
                    None => plan.runner,
                }
            });
            let drag_label = label.to_owned();
            let row = div()
                .id(format!("dl-src-row-{idx}"))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(theme::s_8())
                .px(theme::s_8())
                .py(theme::s_6())
                .bg(theme::wash())
                .border(theme::border_1())
                .border_color(if entry.enabled {
                    theme::line()
                } else {
                    theme::wash_strong()
                })
                .rounded(theme::r_8())
                .cursor_grab()
                .on_drag(
                    DragDownloadSource { source: src },
                    move |_val, _off, _w, cx| {
                        cx.new(|_| DragSourcePreview {
                            label: drag_label.clone(),
                        })
                    },
                )
                .drag_over::<DragDownloadSource>(|style, _, _, _| {
                    style.border_color(theme::signal_line())
                })
                .on_drop(
                    cx.listener(move |this, dragged: &DragDownloadSource, _w, cx| {
                        this.move_download_source(dragged.source, src, cx);
                    }),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(theme::s_8())
                        .flex_1()
                        .min_w_0()
                        .child(
                            theme::type_mono(div())
                                .text_color(theme::text_muted())
                                .child(format!("⋮⋮ #{}", idx + 1)),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    theme::type_detail(div())
                                        .text_color(if entry.enabled {
                                            theme::text()
                                        } else {
                                            theme::text_muted()
                                        })
                                        .child(format!("{label}  ·  {hint}")),
                                )
                                .child(
                                    theme::type_caption(div())
                                        .text_color(theme::text_muted())
                                        .child(plan_line.unwrap_or_else(|| {
                                            rust_i18n::t!("toolchain.probing").into_owned()
                                        })),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(theme::s_4())
                        .flex_shrink_0()
                        .child(
                            Button::new(format!("btn-src-up-{idx}"), "↑")
                                .variant(ButtonVariant::Standard)
                                .size(ButtonSize::Small)
                                .disabled(idx == 0)
                                .on_click(cx.listener(move |this, _ev, _w, cx| {
                                    this.step_download_source(idx, -1, cx);
                                })),
                        )
                        .child(
                            Button::new(format!("btn-src-dn-{idx}"), "↓")
                                .variant(ButtonVariant::Standard)
                                .size(ButtonSize::Small)
                                .disabled(idx + 1 >= total_sources)
                                .on_click(cx.listener(move |this, _ev, _w, cx| {
                                    this.step_download_source(idx, 1, cx);
                                })),
                        )
                        .child({
                            let mut switch = div()
                                .id(format!("btn-src-toggle-{idx}"))
                                .w(theme::s_32() + theme::s_6())
                                .h(theme::s_20())
                                .p(theme::s_2())
                                .rounded(theme::r_12())
                                .flex()
                                .flex_row()
                                .items_center()
                                .cursor_pointer()
                                .bg(if entry.enabled {
                                    theme::signal()
                                } else {
                                    theme::wash_strong()
                                })
                                .border(theme::border_1())
                                .border_color(if entry.enabled {
                                    theme::signal_line()
                                } else {
                                    theme::line()
                                })
                                .on_click(cx.listener(move |this, _ev, _w, cx| {
                                    this.toggle_download_source(src, cx);
                                }));
                            switch = if entry.enabled {
                                switch.justify_end()
                            } else {
                                switch.justify_start()
                            };
                            switch.child(
                                div()
                                    .w(theme::s_12() + theme::s_2())
                                    .h(theme::s_12() + theme::s_2())
                                    .rounded(theme::r_12())
                                    .bg(theme::card()),
                            )
                        }),
                );
            priority_list = priority_list.child(row);
        }
        card = card.child(priority_list);

        let probe_header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .pt(theme::s_8())
            .border_t(theme::border_1())
            .border_color(theme::line())
            .child(
                theme::type_detail(div())
                    .child(rust_i18n::t!("toolchain.cli_status_title").into_owned()),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme::s_6())
                    .child(
                        Button::new(
                            "btn-install-hfd",
                            if self.hfd_installing {
                                rust_i18n::t!("toolchain.hfd_installing").into_owned()
                            } else {
                                rust_i18n::t!("toolchain.install_hfd_action").into_owned()
                            },
                        )
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .disabled(self.hfd_installing)
                        .on_click(cx.listener(|this, _ev, _w, cx| {
                            this.install_hfd_async(cx);
                        })),
                    )
                    .child(
                        Button::new(
                            "btn-reprobe-toolchain",
                            rust_i18n::t!("toolchain.reprobe_action").into_owned(),
                        )
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .disabled(self.toolchain_probing)
                        .on_click(cx.listener(|this, _ev, _w, cx| {
                            this.probe_toolchain_async(cx);
                        })),
                    ),
            );
        card = card.child(probe_header);

        if let Some(report) = &self.toolchain_report {
            let tools = [
                ("gh", &report.gh),
                ("uv", &report.uv),
                ("uvx", &report.uvx),
                ("Git Bash", &report.git_bash),
                ("hf", &report.hf),
                ("hfd.sh", &report.hfd),
                ("aria2c", &report.aria2c),
                ("modelscope", &report.modelscope),
            ];
            let mut list = div()
                .flex()
                .flex_col()
                .gap(theme::s_4())
                .p(theme::s_8())
                .bg(theme::wash())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_8());
            for (name, avail) in tools {
                let (badge, color) = match avail {
                    ToolAvailability::Installed { detail, location } => {
                        let suffix = detail.as_deref().unwrap_or(location.as_str());
                        (format!("✓ {suffix}"), theme::synced())
                    }
                    ToolAvailability::ViaUvx { command, .. } => (
                        format!("⚡ {} (`{command}`)", rust_i18n::t!("toolchain.via_uvx")),
                        theme::signal(),
                    ),
                    ToolAvailability::Missing => (
                        format!("✕ {}", rust_i18n::t!("toolchain.missing")),
                        theme::text_muted(),
                    ),
                };
                list = list.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(theme::s_8())
                        .child(theme::type_mono(div()).child(name))
                        .child(
                            theme::type_caption(div())
                                .text_color(color)
                                .overflow_hidden()
                                .child(badge),
                        ),
                );
            }
            if let Some(script_path) = &report.hfd_script_without_bash {
                list = list.child(
                    theme::type_caption(div())
                        .text_color(theme::signal())
                        .child(format!(
                            "⚠ {} ({})",
                            rust_i18n::t!("toolchain.hfd_needs_git_bash"),
                            script_path.display()
                        )),
                );
            }
            card = card.child(list);

            // Privacy-zero-retention CLI account auth section (gh + hf / uvx)
            let render_auth_badge = |status: &CliAuthStatus| -> (String, gpui::Hsla) {
                match status {
                    CliAuthStatus::Authenticated { summary } => {
                        (format!("✓ {summary}"), theme::synced())
                    }
                    CliAuthStatus::NotAuthenticated { detail } => {
                        let suffix = detail.as_deref().unwrap_or("");
                        let msg = if suffix.is_empty() {
                            format!("✕ {}", rust_i18n::t!("auth.not_logged_in"))
                        } else {
                            format!("✕ {} ({suffix})", rust_i18n::t!("auth.not_logged_in"))
                        };
                        (msg, theme::signal())
                    }
                    CliAuthStatus::Unavailable { reason } => (reason.clone(), theme::text_muted()),
                }
            };
            let (gh_status_text, gh_status_color) = render_auth_badge(&report.gh_auth);
            let (hf_status_text, hf_status_color) = render_auth_badge(&report.hf_auth);
            let gh_usable = report.gh.is_usable();
            let hf_usable = report.hf.is_usable();

            let mut auth_section = div()
                .flex()
                .flex_col()
                .gap(theme::s_8())
                .pt(theme::s_8())
                .border_t(theme::border_1())
                .border_color(theme::line())
                .child(
                    theme::type_detail(div())
                        .child(rust_i18n::t!("auth.section_title").into_owned()),
                )
                .child(
                    theme::type_caption(div())
                        .text_color(theme::text_muted())
                        .child(rust_i18n::t!("auth.privacy_notice").into_owned()),
                );

            let mut gh_box = div()
                .flex()
                .flex_col()
                .gap(theme::s_6())
                .p(theme::s_8())
                .bg(theme::wash())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_8())
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(theme::s_8())
                        .child(theme::type_mono(div()).child("GitHub CLI (gh)"))
                        .child(
                            theme::type_caption(div())
                                .text_color(gh_status_color)
                                .overflow_hidden()
                                .child(gh_status_text),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(theme::s_6())
                        .w_full()
                        .min_w_0()
                        .child(div().flex_1().min_w_0().child(self.gh_token_input.clone()))
                        .child(
                            Button::new(
                                "btn-open-gh-token",
                                rust_i18n::t!("auth.open_create_token").into_owned(),
                            )
                            .variant(ButtonVariant::Standard)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                |_this, _ev, _w, _cx| {
                                    open_url_in_browser(GITHUB_CREATE_TOKEN_URL);
                                },
                            )),
                        )
                        .child(
                            Button::new(
                                "btn-login-gh",
                                if self.gh_auth_busy {
                                    rust_i18n::t!("auth.verifying").into_owned()
                                } else {
                                    rust_i18n::t!("auth.verify_login").into_owned()
                                },
                            )
                            .variant(ButtonVariant::Primary)
                            .size(ButtonSize::Small)
                            .disabled(!gh_usable || self.gh_auth_busy)
                            .on_click(cx.listener(
                                |this, _ev, _w, cx| {
                                    this.submit_gh_token_auth(cx);
                                },
                            )),
                        ),
                );
            if let Some(msg) = &self.gh_auth_notice {
                gh_box = gh_box.child(theme::type_caption(div()).child(msg.clone()));
            }

            let mut hf_box = div()
                .flex()
                .flex_col()
                .gap(theme::s_6())
                .p(theme::s_8())
                .bg(theme::wash())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_8())
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(theme::s_8())
                        .child(theme::type_mono(div()).child("Hugging Face (hf / uvx)"))
                        .child(
                            theme::type_caption(div())
                                .text_color(hf_status_color)
                                .overflow_hidden()
                                .child(hf_status_text),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(theme::s_6())
                        .w_full()
                        .min_w_0()
                        .child(div().flex_1().min_w_0().child(self.hf_token_input.clone()))
                        .child(
                            Button::new(
                                "btn-open-hf-token",
                                rust_i18n::t!("auth.open_create_token").into_owned(),
                            )
                            .variant(ButtonVariant::Standard)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                |_this, _ev, _w, _cx| {
                                    open_url_in_browser(HF_CREATE_TOKEN_URL);
                                },
                            )),
                        )
                        .child(
                            Button::new(
                                "btn-login-hf",
                                if self.hf_auth_busy {
                                    rust_i18n::t!("auth.verifying").into_owned()
                                } else {
                                    rust_i18n::t!("auth.verify_login").into_owned()
                                },
                            )
                            .variant(ButtonVariant::Primary)
                            .size(ButtonSize::Small)
                            .disabled(!hf_usable || self.hf_auth_busy)
                            .on_click(cx.listener(
                                |this, _ev, _w, cx| {
                                    this.submit_hf_token_auth(cx);
                                },
                            )),
                        ),
                );
            if let Some(msg) = &self.hf_auth_notice {
                hf_box = hf_box.child(theme::type_caption(div()).child(msg.clone()));
            }

            auth_section = auth_section.child(gh_box).child(hf_box);
            card = card.child(auth_section);
        } else {
            card = card.child(
                theme::type_caption(div())
                    .text_color(theme::text_muted())
                    .child(rust_i18n::t!("toolchain.probing").into_owned()),
            );
        }

        card
    }
    /// Renders the floating 2-level Workbench model cascader (`Directory ▸ Model`).
    /// Level 2 stays hidden until the user hovers or clicks a directory in Level 1.
    #[expect(
        clippy::too_many_lines,
        reason = "renders deferred backdrop, level-1 directory column, and conditional level-2 model list"
    )]
    fn render_model_cascader_overlay(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        if !self.model_cascader_open {
            return div().into_any_element();
        }
        let quick_models = {
            let lib = self.library_model_entries();
            if lib.is_empty() {
                self.telemetry.lock().models.clone()
            } else {
                lib
            }
        };
        let groups = group_models_by_dir(&quick_models);
        if groups.is_empty() {
            return div().into_any_element();
        }

        let vp = window.viewport_size();
        let raw = self
            .model_cascader_pos
            .unwrap_or_else(|| gpui::point(theme::s_32() * 9.0, theme::s_32() * 9.0));
        let col1_w = theme::s_32() * 9.0;
        let col2_w = theme::s_32() * 9.5;
        let has_level2 = self.model_cascader_hovered_group.is_some();
        let total_w = if has_level2 {
            col1_w + col2_w + theme::s_8()
        } else {
            col1_w
        };
        let est_h = theme::s_32() * 9.0;
        let pos_x = raw
            .x
            .clamp(theme::s_8(), (vp.width - total_w).max(theme::s_8()));
        let pos_y =
            (raw.y + theme::s_12()).clamp(theme::s_8(), (vp.height - est_h).max(theme::s_8()));

        let mut level1 = div()
            .flex()
            .flex_col()
            .gap(theme::s_2())
            .p(theme::s_6())
            .w(col1_w)
            .bg(theme::card())
            .border(theme::border_1())
            .border_color(theme::line())
            .rounded(theme::r_8())
            .shadow(theme::elev_2());

        for (g_idx, (dir_key, models)) in groups.iter().enumerate() {
            let is_hovered = self.model_cascader_hovered_group.as_deref() == Some(dir_key.as_str());
            let label = format_short_dir(std::path::Path::new(dir_key), 30);
            let dir_hover = dir_key.clone();
            let dir_click = dir_key.clone();
            level1 = level1.child(
                div()
                    .id(format!("wb-casc-dir-{g_idx}"))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(theme::s_6())
                    .px(theme::s_8())
                    .py(theme::s_6())
                    .rounded(theme::r_6())
                    .bg(if is_hovered {
                        theme::wash_strong()
                    } else {
                        theme::card()
                    })
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::wash()))
                    .on_mouse_move(cx.listener(move |this, _ev, _w, cx| {
                        if this.model_cascader_hovered_group.as_deref() != Some(dir_hover.as_str())
                        {
                            this.model_cascader_hovered_group = Some(dir_hover.clone());
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |this, _ev, _w, cx| {
                        this.model_cascader_hovered_group = Some(dir_click.clone());
                        this.selected_model_group = Some(dir_click.clone());
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .child(theme::type_detail(div()).child(label)),
                    )
                    .child(
                        theme::type_caption(div())
                            .text_color(theme::text_muted())
                            .child(format!("{} ▸", models.len())),
                    ),
            );
        }

        let mut popup = div()
            .id("wb-cascader-popup")
            .occlude()
            .absolute()
            .left(pos_x)
            .top(pos_y)
            .flex()
            .flex_row()
            .items_start()
            .gap(theme::s_4())
            .on_mouse_down(gpui::MouseButton::Left, |_ev, _w, cx| {
                cx.stop_propagation();
            })
            .child(level1);

        if let Some(active_dir) = &self.model_cascader_hovered_group
            && let Some((hovered_idx, (_, models))) = groups
                .iter()
                .enumerate()
                .find(|(_, (k, _))| k == active_dir)
        {
            let row_step = theme::s_32();
            let max_offset = (vp.height - pos_y - theme::s_32() * 4.0).max(theme::s_2());
            let level2_offset = (row_step * hovered_idx as f32).min(max_offset);
            let mut level2 = div()
                .flex()
                .flex_col()
                .gap(theme::s_2())
                .p(theme::s_6())
                .w(col2_w)
                .bg(theme::card())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_8())
                .shadow(theme::elev_2());

            for (m_idx, model) in models.iter().enumerate() {
                let is_selected = self.selected_model.as_deref() == Some(model.path.as_path());
                let size_gib = model.size_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
                let model_path = model.path.clone();
                let dir_owned = active_dir.clone();
                level2 = level2.child(
                    div()
                        .id(format!("wb-casc-model-{m_idx}"))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(theme::s_8())
                        .px(theme::s_8())
                        .py(theme::s_6())
                        .rounded(theme::r_6())
                        .bg(if is_selected {
                            theme::wash_strong()
                        } else {
                            theme::card()
                        })
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::wash()))
                        .on_click(cx.listener(move |this, _ev, _w, cx| {
                            this.selected_model_group = Some(dir_owned.clone());
                            this.model_cascader_open = false;
                            this.model_cascader_hovered_group = None;
                            this.select_model_path(model_path.clone(), cx);
                        }))
                        .child(div().flex_1().min_w_0().overflow_hidden().child(
                            theme::type_detail(div()).child(format!(
                                "{}{}",
                                if is_selected { "✓ " } else { "" },
                                model.name
                            )),
                        ))
                        .child(
                            theme::type_caption(div())
                                .text_color(theme::text_muted())
                                .child(format!("{size_gib:.1}G")),
                        ),
                );
            }
            popup = popup.child(div().pt(level2_offset).child(level2));
        }

        gpui::deferred(
            div()
                .id("wb-cascader-backdrop")
                .occlude()
                .absolute()
                .inset_0()
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _ev, _w, cx| {
                        this.model_cascader_open = false;
                        this.model_cascader_hovered_group = None;
                        cx.notify();
                    }),
                )
                .child(popup),
        )
        .with_priority(1)
        .into_any_element()
    }
}

#[derive(Clone, Copy, Debug)]
struct DragDownloadSource {
    source: DownloadSourceKind,
}

struct DragSourcePreview {
    label: String,
}

impl Render for DragSourcePreview {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(theme::s_8())
            .py(theme::s_4())
            .bg(theme::card())
            .border(theme::border_1())
            .border_color(theme::signal_line())
            .rounded(theme::r_6())
            .shadow(theme::elev_2())
            .child(theme::type_detail(div()).child(self.label.clone()))
    }
}

fn download_source_meta(source: DownloadSourceKind) -> (&'static str, String) {
    match source {
        DownloadSourceKind::ModelScope => (
            "ModelScope (魔搭)",
            rust_i18n::t!("toolchain.src_modelscope_hint").into_owned(),
        ),
        DownloadSourceKind::HfMirror => (
            "hf-mirror.com",
            rust_i18n::t!("toolchain.src_hfmirror_hint").into_owned(),
        ),
        DownloadSourceKind::HuggingFace => (
            "HuggingFace 官方",
            rust_i18n::t!("toolchain.src_hf_hint").into_owned(),
        ),
    }
}

impl Render for BasaltShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match self.page {
            Page::Workbench => self.render_workbench(cx).into_any_element(),
            Page::Models => self.render_models(window, cx).into_any_element(),
            Page::Config => self.config_studio.clone().into_any_element(),
            Page::Chat => self.chat_pane.clone().into_any_element(),
            Page::Logs => monitor::render_monitor_page(self, cx).into_any_element(),
            Page::Settings => self.render_settings(cx).into_any_element(),
        };

        let main_pane = if self.page == Page::Chat {
            div()
                .flex()
                .flex_col()
                .size_full()
                .min_h_0()
                .min_w_0()
                .overflow_hidden()
                .p(theme::s_24())
                .bg(theme::paper())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_12())
                .shadow(theme::elev_2())
                .child(content)
                .into_any_element()
        } else {
            div()
                .id("main-scroll-viewport")
                .flex()
                .flex_col()
                .size_full()
                .min_h_0()
                .min_w_0()
                .overflow_y_scroll()
                .track_scroll(&self.main_scroll_handle)
                .p(theme::s_24())
                .bg(theme::paper())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_12())
                .shadow(theme::elev_2())
                .child(content)
                .into_any_element()
        };

        div()
            .relative()
            .ui_font()
            .flex()
            .size_full()
            .bg(theme::frame())
            .text_color(theme::text())
            .child(self.render_sidebar(cx))
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .min_h_0()
                    .min_w_0()
                    .p(theme::s_8())
                    .child(main_pane),
            )
            .child(monitor::render_col_context_menu_overlay(self, window, cx))
            .child(self.render_model_cascader_overlay(window, cx))
    }
}

fn setting_row(label: String, control: impl IntoElement) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .child(theme::type_dense(div()).child(label))
        .child(control)
}

/// Renders one summary card of the Models workspace stats strip.
fn workspace_stat_card(label: &str, value: String) -> gpui::Div {
    div()
        .flex_1()
        .min_w(theme::s_32() * 4.0)
        .flex()
        .flex_col()
        .gap(theme::s_2())
        .p(theme::s_12())
        .bg(theme::card())
        .border(theme::border_1())
        .border_color(theme::line())
        .rounded(theme::r_8())
        .child(theme::type_caption(div()).child(label.to_owned()))
        .child(
            theme::type_detail(div())
                .font_weight(theme::FW_STRONG)
                .child(value),
        )
}

const MODEL_FLAG: &str = "--model ";

/// Rewrites `existing` so that it carries `--model "<model_path>"`, preserving any other
/// Builds the fixed auto-filled base launch arguments from the selected model.
fn auto_launch_args(selected_model: Option<&std::path::Path>) -> Option<String> {
    selected_model.map(|path| format!("serve --model \"{}\"", path.display()))
}

/// Builds the Plan-A default launch command displayed in the read-only preview bar.
///
/// Per Basalt's official CLI rules (`docs/configuration/index.md`), `--model` cannot be combined
/// with `--config` (the config file's `models` entries specify the model path). Therefore:
/// - With `--config`: `serve --config "<cfg>" --host 127.0.0.1 --port <internal_port> [preset_args]`
/// - Without `--config`: `serve --model "<model>" --host 127.0.0.1 --port <internal_port> [preset_args]`
fn default_launch_preview_plan_a(
    selected_model: Option<&std::path::Path>,
    config_path: Option<&std::path::Path>,
    preset_args: Option<&str>,
    internal_port: u16,
) -> Option<String> {
    let mut parts = Vec::new();
    let preset = preset_args.map(str::trim).filter(|s| !s.is_empty());

    if let Some(cfg) = config_path {
        parts.push(format!("serve --config \"{}\"", cfg.display()));
    } else if let Some(model) = selected_model {
        parts.push(format!("serve --model \"{}\"", model.display()));
    } else {
        return preset.map(|p| compose_launch_args(None, p));
    }

    let has_preset_host = preset.is_some_and(|p| p.contains("--host"));
    let has_preset_port = preset.is_some_and(|p| p.contains("--port"));
    if !has_preset_host {
        parts.push("--host 127.0.0.1".to_owned());
    }
    if !has_preset_port {
        parts.push(format!("--port {internal_port}"));
    }

    if let Some(p) = preset {
        // Strip redundant leading `serve ` when combining with our base command.
        let stripped = p.strip_prefix("serve ").map_or(p, str::trim);
        if !stripped.is_empty() {
            parts.push(stripped.to_owned());
        }
    }

    Some(parts.join(" "))
}

/// Appends optional user manual arguments after the Plan-A default command.
fn compose_plan_a_launch_args(
    selected_model: Option<&std::path::Path>,
    config_path: Option<&std::path::Path>,
    preset_args: Option<&str>,
    internal_port: u16,
    manual_args: &str,
) -> String {
    let extra = manual_args.trim();
    if extra == "serve" || extra.starts_with("serve ") {
        return extra.to_owned();
    }
    match default_launch_preview_plan_a(selected_model, config_path, preset_args, internal_port) {
        Some(base) if extra.is_empty() => base,
        Some(base) => format!("{base} {extra}"),
        None => compose_launch_args(None, extra),
    }
}

/// Merges existing preset arguments with manual input when saving or updating a preset.
fn merge_preset_args(existing: Option<&str>, manual: &str, editing: bool) -> String {
    let manual = manual.trim();
    if editing {
        return manual.to_owned();
    }
    let existing = existing.map_or("", str::trim);
    if manual.is_empty() {
        return existing.to_owned();
    }
    if existing.is_empty()
        || manual == "serve"
        || manual.starts_with("serve ")
        || manual.contains(MODEL_FLAG)
        || manual.contains("--config")
    {
        return manual.to_owned();
    }
    format!("{existing} {manual}")
}

/// Combines the fixed auto-filled model arguments with optional manual extra arguments.
///
/// - If the user entered a full `serve ...` command, it is used verbatim.
/// - If the user entered `--config ...` or `--model ...` without leading `serve`, `serve ` is
///   prepended automatically so Basalt's CLI accepts it without duplicating `--model`.
/// - Otherwise, the selected model's `serve --model "<path>"` base is combined with `manual_args`.
fn compose_launch_args(selected_model: Option<&std::path::Path>, manual_args: &str) -> String {
    let extra = manual_args.trim();
    if extra == "serve" || extra.starts_with("serve ") {
        return extra.to_owned();
    }
    if extra.contains(MODEL_FLAG) || extra.contains("--config") {
        return format!("serve {extra}");
    }
    match auto_launch_args(selected_model) {
        Some(base) if extra.is_empty() => base,
        Some(base) => format!("{base} {extra}"),
        None => extra.to_owned(),
    }
}

/// Returns the byte length of the leading root/prefix of `s` (e.g. `C:\`, `\\server\share\`,
/// or `/`). Falls back to `0` for relative paths.
fn root_prefix_len(s: &str) -> usize {
    let bytes = s.as_bytes();
    let is_sep = |b: u8| b == b'\\' || b == b'/';

    // UNC-style prefix: \\server\share
    if bytes.len() >= 2 && is_sep(bytes[0]) && is_sep(bytes[1]) {
        let mut idx = 2;
        let mut slashes = 0;
        while idx < bytes.len() && slashes < 2 {
            if is_sep(bytes[idx]) {
                slashes += 1;
                idx += 1;
            } else {
                idx += 1;
            }
        }
        return idx;
    }

    // Windows drive prefix: C:\ or C:/
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return 2 + usize::from(bytes.len() >= 3 && is_sep(bytes[2]));
    }

    // Absolute POSIX path.
    usize::from(!bytes.is_empty() && is_sep(bytes[0]))
}

/// Shortens `path` for compact UI display: when the full string exceeds `max_chars`, the
/// leading root/prefix and the trailing leaf component are preserved with a middle ellipsis,
/// guaranteeing the result never exceeds `max_chars`.
fn format_short_dir(path: &std::path::Path, max_chars: usize) -> String {
    const ELLIPSIS: &str = "...";
    let full = path.to_string_lossy();
    if full.chars().count() <= max_chars {
        return full.into_owned();
    }

    let root_len = root_prefix_len(&full);
    let root = &full[..root_len];
    let rest = &full[root_len..];
    let leaf = rest.rsplit(['/', '\\']).next().unwrap_or(rest);

    let root_chars = root.chars().count();
    let leaf_chars = leaf.chars().count();
    let ellipsis_chars = ELLIPSIS.chars().count();

    if root_chars + ellipsis_chars + leaf_chars <= max_chars {
        return format!("{root}{ELLIPSIS}{leaf}");
    }

    // Even root + ellipsis + leaf does not fit: truncate the leaf tail.
    let leaf_budget = max_chars.saturating_sub(root_chars + ellipsis_chars);
    let leaf_short: String = leaf.chars().take(leaf_budget).collect();
    format!("{root}{ELLIPSIS}{leaf_short}")
}

/// Groups models by their parent directory string, deterministically ordered by directory key.
fn group_models_by_dir(models: &[LocalModel]) -> Vec<(String, Vec<LocalModel>)> {
    let mut grouped: BTreeMap<String, Vec<LocalModel>> = BTreeMap::new();
    for model in models {
        let key = model
            .path
            .parent()
            .map_or_default(|p| p.to_string_lossy().into_owned());
        grouped.entry(key).or_default().push(model.clone());
    }
    grouped.into_iter().collect()
}

/// Adaptive background sampler: polls every 2 s while the engine is active and backs off to 4 s
/// while idle to avoid desktop micro-stutter on Windows NVIDIA drivers.
fn spawn_telemetry_sampler(
    telemetry: Arc<Mutex<LiveTelemetry>>,
    engine_active: Arc<AtomicBool>,
    explicit_exe: Option<String>,
    explicit_models_dir: Option<String>,
) {
    basalt_platform::spawn_thread("basalt-telemetry", move || {
        let engines_dir = basalt_platform::paths::engines_dir().ok();
        let models_dir = explicit_models_dir
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| basalt_platform::paths::models_dir().ok());
        let discovered_exe = engines_dir
            .as_deref()
            .and_then(|dir| discover_basalt_build(dir, explicit_exe.as_deref()));
        let models = models_dir.as_deref().map_or_default(discover_local_models);

        {
            let mut guard = telemetry.lock();
            guard.discovered_exe = discovered_exe;
            guard.models = models;
        }

        loop {
            let hardware = probe_hardware();
            {
                let mut guard = telemetry.lock();
                guard.history.push(&hardware);
                guard.hardware = hardware;
                guard.generation = guard.generation.wrapping_add(1);
            }
            let interval = if engine_active.load(Ordering::Relaxed) {
                Duration::from_secs(2)
            } else {
                Duration::from_secs(4)
            };
            std::thread::sleep(interval);
        }
    });
}

/// Returns the current wall-clock time in Unix epoch milliseconds.
fn format_model_summary(model: &lifecycle::ApiModelSummary) -> String {
    if model.path.as_os_str().is_empty() {
        format!("{} · {}", model.name, model.hash_short)
    } else {
        format!(
            "{} · {} · {}",
            model.name,
            model.hash_short,
            model.path.display()
        )
    }
}

fn api_state_label(state: &str) -> String {
    let key = match state {
        "Starting" => "api_models.state_starting",
        "Ready" => "api_models.state_ready",
        "Failed" => "api_models.state_failed",
        _ => "api_models.state_idle",
    };
    rust_i18n::t!(key).into_owned()
}

/// Formats a Unix epoch millisecond timestamp as a fixed UTC timestamp string.
fn format_unix_ms_utc(ms: u64) -> String {
    let secs = ms / 1000;
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = u64::try_from(z - era * 146_097).unwrap_or(0);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = i64::try_from(yoe).unwrap_or(0) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC")
}

fn current_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Resolves the executable path that should receive an in-place self-update.
///
/// When running from a retired `basalt-ui.old.*.exe` hot-swap copy, the fresh sibling
/// `basalt-ui.exe` is the real target.
fn resolve_app_update_target(current: &std::path::Path) -> PathBuf {
    let exe_name = if cfg!(windows) {
        "basalt-ui.exe"
    } else {
        "basalt-ui"
    };
    if let (Some(name), Some(parent)) = (
        current.file_name().and_then(std::ffi::OsStr::to_str),
        current.parent(),
    ) && name.to_ascii_lowercase().starts_with("basalt-ui.old.")
    {
        let sibling = parent.join(exe_name);
        if sibling.is_file() {
            return sibling;
        }
    }
    current.to_path_buf()
}

fn apply_visual_settings(settings: &Settings) {
    theme::set_theme_mode(settings.theme);
    theme::set_scale_pct(settings.scale_pct);
    rust_i18n::set_locale(settings.language.as_locale());
}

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

#[cfg(test)]
mod tests {
    use super::{
        compose_launch_args, compose_plan_a_launch_args, default_launch_preview_plan_a,
        format_short_dir, group_models_by_dir, merge_preset_args,
    };
    use basalt_engines::basalt::LocalModel;
    use std::path::{Path, PathBuf};

    fn model(name: &str, path: &str) -> LocalModel {
        LocalModel {
            name: name.to_owned(),
            path: PathBuf::from(path),
            size_bytes: 1024,
        }
    }

    #[test]
    fn short_dir_returns_full_path_unchanged() {
        let path = Path::new("models/a.gguf");
        assert_eq!(format_short_dir(path, 64), "models/a.gguf");
        // Exactly at the boundary is still unchanged.
        assert_eq!(format_short_dir(path, 13), "models/a.gguf");
    }

    #[test]
    fn long_dir_uses_middle_ellipsis_within_budget() {
        let path = Path::new("D:\\tools\\Basalt\\data\\models\\archive\\qwen3-32b-instruct.gguf");
        let out = format_short_dir(path, 40);
        assert!(out.chars().count() <= 40, "exceeded budget: {out}");
        assert!(out.starts_with("D:\\"), "lost root prefix: {out}");
        assert!(out.ends_with("qwen3-32b-instruct.gguf"), "lost leaf: {out}");
        assert!(out.contains("..."), "missing ellipsis: {out}");
    }

    #[test]
    fn long_dir_truncates_leaf_when_budget_is_tight() {
        let path = Path::new("/very/long/models/folder/chain/model-file.gguf");
        let out = format_short_dir(path, 12);
        assert!(out.chars().count() <= 12, "exceeded budget: {out}");
        assert!(out.starts_with('/'), "lost root prefix: {out}");
        assert!(out.contains("..."), "missing ellipsis: {out}");
    }

    #[test]
    fn group_models_orders_groups_deterministically() {
        let models = vec![
            model("b", "/models/zeta/b.gguf"),
            model("a", "/models/alpha/a.gguf"),
            model("c", "/models/zeta/c.gguf"),
            model("root", "root.gguf"),
        ];
        let groups = group_models_by_dir(&models);
        let keys: Vec<&str> = groups.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, vec!["", "/models/alpha", "/models/zeta"]);
        assert_eq!(groups[0].1.len(), 1);
        assert_eq!(groups[1].1[0].name, "a");
        assert_eq!(groups[2].1.len(), 2);
        assert_eq!(groups[2].1[0].name, "b");
        assert_eq!(groups[2].1[1].name, "c");
    }

    #[test]
    fn group_models_handles_empty_input() {
        assert!(group_models_by_dir(&[]).is_empty());
    }

    #[test]
    fn compose_launch_args_prepends_serve_for_config_override() {
        let selected = PathBuf::from(r"D:\models\demo.basalt");
        assert_eq!(
            compose_launch_args(
                Some(&selected),
                r#"--config "D:\Plinth\basalt_config.json""#
            ),
            r#"serve --config "D:\Plinth\basalt_config.json""#
        );
        assert_eq!(
            compose_launch_args(
                Some(&selected),
                r#"serve --config "D:\Plinth\basalt_config.json""#
            ),
            r#"serve --config "D:\Plinth\basalt_config.json""#
        );
        assert_eq!(
            compose_launch_args(Some(&selected), "--kv int8"),
            r#"serve --model "D:\models\demo.basalt" --kv int8"#
        );

        let cfg = PathBuf::from(r"D:\Plinth\cli-agent\agent.config.json");
        assert_eq!(
            default_launch_preview_plan_a(Some(&selected), Some(&cfg), None, 15555).as_deref(),
            Some(
                r#"serve --config "D:\Plinth\cli-agent\agent.config.json" --host 127.0.0.1 --port 15555"#
            )
        );
        assert_eq!(
            compose_plan_a_launch_args(Some(&selected), Some(&cfg), None, 15555, ""),
            r#"serve --config "D:\Plinth\cli-agent\agent.config.json" --host 127.0.0.1 --port 15555"#
        );
        assert_eq!(
            compose_plan_a_launch_args(Some(&selected), Some(&cfg), None, 15555, "--port 4321"),
            r#"serve --config "D:\Plinth\cli-agent\agent.config.json" --host 127.0.0.1 --port 15555 --port 4321"#
        );
        assert_eq!(
            compose_plan_a_launch_args(Some(&selected), None, None, 15555, "--kv int8"),
            r#"serve --model "D:\models\demo.basalt" --host 127.0.0.1 --port 15555 --kv int8"#
        );
        assert_eq!(
            merge_preset_args(Some("--kv int8"), "--max-context 153600", false),
            "--kv int8 --max-context 153600"
        );
        assert_eq!(
            merge_preset_args(Some("--kv int8"), "--kv fp8", true),
            "--kv fp8"
        );
    }
}
