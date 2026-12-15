use basalt_ui::components::{Button, ButtonSize, ButtonVariant};
use basalt_ui::theme;
use gpui::{Context, ParentElement, Styled, div};

use crate::api_models;
use crate::models_workspace::{WorkspaceRow, fmt_mib_gib, format_context_label};
use crate::{
    ApiAliasEditTarget, BasaltShell, default_launch_preview_plan_a, format_unix_ms_utc, setting_row,
};

impl BasaltShell {
    /// Renders the right-hand inspector for the selected workspace row: runtime & VRAM
    /// facts, API access controls, and launch configuration entry points.
    #[expect(
        clippy::too_many_lines,
        reason = "composes the runtime, API, and launch-config sections of the inspector"
    )]
    pub(crate) fn render_workspace_inspector(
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
}
