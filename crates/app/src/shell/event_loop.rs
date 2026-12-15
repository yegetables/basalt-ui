use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Duration;

use basalt_engines::python_env::PythonEnvReport;
use basalt_engines::supervisor::EngineStatus;
use basalt_gateway::{GatewayHandle, UpstreamTarget};
use basalt_platform::dialog::resolve_basalt_exe_in_dir;
use basalt_platform::tray::{TrayAction, set_main_windows_visible};
use gpui::Context;

use crate::config_editor::GpuChoice;
use crate::config_studio::ConfigStudio;
use crate::{APP_AUTO_CHECK_INTERVAL_MS, ApiAliasEditTarget, BasaltShell, Page, current_unix_ms};

impl BasaltShell {
    #[expect(
        clippy::too_many_lines,
        reason = "single 120ms polling loop fans every pending transition into shell updates"
    )]
    pub(crate) fn spawn_ui_loop(cx: &mut Context<Self>) {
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
                            if shell.python_env_auto_prepare {
                                shell.python_env_auto_prepare = false;
                                if matches!(
                                    shell.python_env_report.as_ref(),
                                    Some(
                                        PythonEnvReport::MissingVenv { .. }
                                            | PythonEnvReport::MissingPackages { .. }
                                    )
                                ) {
                                    // One-shot auto-install: the flag is cleared before the
                                    // background install starts so failures never loop.
                                    shell.trigger_install_python_deps(cx);
                                }
                            }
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
                            shell.python_env_auto_prepare = true;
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
                                    shell.python_env_auto_prepare = true;
                                    shell.request_doctor_preflight(cx);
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

                        if shell.poll_doctor_preflight(cx) {
                            dirty = true;
                        }
                        if shell.auto_probe_doctor_preflight(cx) {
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
                        if shell.monitor.engine.tick(&shell.last_status) {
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
    }
}
