use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use basalt_core::PypiMirror;
use basalt_engines::basalt::discover_basalt_build;
use basalt_engines::basalt_config::sync_config_before_launch;
use basalt_engines::contract::{EngineBuild, EngineId};
use basalt_engines::python_env::{
    PythonEnvReport, download_uv_binary, inspect_python_env, install_with_system_pip,
    install_with_uv, resolve_uv,
};
use basalt_engines::raw_args::build_raw_launch;
use basalt_platform::dialog::spawn_pick_uv_exe;
use basalt_platform::tray::set_launch_at_startup;
use basalt_ui::components::{Button, ButtonSize, ButtonVariant};
use basalt_ui::theme;
use gpui::{Context, ParentElement, Styled, div};

use crate::{BasaltShell, api_models, compose_launch_args, compose_plan_a_launch_args};

impl BasaltShell {
    pub(crate) fn save_command_preset(&mut self, cx: &mut Context<Self>) {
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
    pub(crate) fn start_engine(&mut self, cx: &mut Context<Self>) {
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

    pub(crate) fn effective_basalt_exe_path(&self, cx: &Context<Self>) -> Option<String> {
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

    pub(crate) fn probe_python_env(&mut self, cx: &mut Context<Self>) {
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

    pub(crate) fn active_requirements_target(&self) -> Option<(PathBuf, PathBuf)> {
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

    pub(crate) fn trigger_install_python_deps(&mut self, cx: &mut Context<Self>) {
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

    pub(crate) fn spawn_python_install_with_uv(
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

    pub(crate) fn confirm_download_uv_and_install(&mut self, cx: &mut Context<Self>) {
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

    pub(crate) fn confirm_install_with_pip(&mut self, cx: &mut Context<Self>) {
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

    pub(crate) fn pick_uv_exe(&self, cx: &mut Context<Self>) {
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

    pub(crate) fn save_uv_path(&mut self, cx: &mut Context<Self>) {
        let raw = self.uv_path_input.read(cx).text().trim().to_owned();
        self.settings.uv_exe_path = (!raw.is_empty()).then_some(raw);
        self.persist_settings();
        self.settings_notice = Some(rust_i18n::t!("settings.uv_saved").into_owned());
        cx.notify();
    }

    pub(crate) fn set_pypi_mirror(&mut self, mirror: PypiMirror, cx: &mut Context<Self>) {
        self.settings.pypi_mirror = mirror;
        self.persist_settings();
        cx.notify();
    }

    pub(crate) fn set_startup_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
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

    pub(crate) fn set_close_to_tray(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.minimize_to_tray_on_close = enabled;
        self.close_to_tray_flag.store(enabled, Ordering::Relaxed);
        self.persist_settings();
        cx.notify();
    }

    #[expect(
        clippy::too_many_lines,
        reason = "renders Python env status bar and optional uv download confirmation prompt"
    )]
    pub(crate) fn render_python_env_bar(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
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
}
