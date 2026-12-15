use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use basalt_core::Settings;
use basalt_core::presets::PresetStore;
use basalt_engines::python_env::PythonEnvReport;
use basalt_engines::supervisor::{EngineStatus, Supervisor};
use basalt_engines::toolchain::ToolchainReport;
use basalt_gateway::GatewayHandle;
use basalt_platform::net::local_ipv4_addresses;
use basalt_platform::tray::{TrayAction, TrayHandle};
use basalt_ui::text_input::TextInput;
use gpui::{AppContext, Context, ScrollHandle};
use parking_lot::Mutex;

use crate::api_models::ConfigAliasChange;
use crate::chat::ChatPane;
use crate::config_editor::ConfigEditorPane;
use crate::config_studio::{ConfigStudio, PresetBindingRequest};
use crate::hub::HubPane;
use crate::lifecycle::ApiRuntime;
use crate::models_workspace::{ModelsFilter, ModelsSort};
use crate::monitor::MonitorState;
use crate::taskbar_progress::TaskbarProgressSync;
use crate::{
    BasaltShell, LiveTelemetry, ModelsSubTab, Page, apply_visual_settings, spawn_telemetry_sampler,
};

impl BasaltShell {
    #[expect(
        clippy::too_many_lines,
        clippy::too_many_arguments,
        reason = "initializes shell entities, tray flags, and polling loop"
    )]
    pub(crate) fn new(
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
            python_env_auto_prepare: false,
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
            doctor_checking: false,
            doctor_state: None,
            doctor_target: None,
            pending_doctor_result: Arc::new(Mutex::new(None)),
            doctor_generation: 0,
            pending_engine_launch: None,
        };

        Self::spawn_ui_loop(cx);

        if matches!(shell.last_status, EngineStatus::Ready { .. }) {
            shell.refresh_gateway_models();
        }
        shell.check_basalt_update(cx);
        shell.probe_toolchain_async(cx);
        shell
    }
}
