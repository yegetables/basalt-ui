use basalt_engines::supervisor::EngineStatus;
use basalt_gateway::GatewayHandle;
use basalt_ui::components::{Button, ButtonSize, ButtonVariant, Card};
use basalt_ui::theme;
use gpui::{Context, IntoElement, ParentElement, Styled, div};

use crate::monitor;
use crate::{
    BasaltShell, Page, auto_launch_args, default_launch_preview_plan_a, format_short_dir,
    group_models_by_dir,
};

impl BasaltShell {
    #[expect(clippy::too_many_lines, reason = "composed GPUI workbench layout")]
    pub(crate) fn render_workbench(&self, cx: &mut Context<Self>) -> impl IntoElement {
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
            .child(self.render_doctor_banner(cx).unwrap_or_else(|| div()))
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

    pub(crate) fn render_update_banner(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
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
}
