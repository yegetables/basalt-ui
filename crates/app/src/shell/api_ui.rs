use std::path::PathBuf;
use std::sync::Arc;

use basalt_gateway::{GatewayKeyEntry, GatewayRuntimeSnapshot};
use basalt_platform::dialog::{reveal_in_file_manager, spawn_save_json_file, spawn_save_log_file};
use basalt_ui::components::{Button, ButtonSize, ButtonVariant, Card};
use basalt_ui::theme;
use gpui::{ClipboardItem, Context, ParentElement, Styled, div};

use crate::{ApiAliasEditTarget, BasaltShell, api_state_label, format_model_summary};

impl BasaltShell {
    /// Selects `path` as the launch model and starts the engine through the Workbench path.
    pub(crate) fn workspace_start_model(&mut self, path: &str, cx: &mut Context<Self>) {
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
    pub(crate) fn toggle_pin_model(&mut self, path: &str, cx: &mut Context<Self>) {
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
    pub(crate) fn workspace_apply_preset(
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
    pub(crate) fn copy_model_path(&mut self, path: &std::path::Path, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(
            path.to_string_lossy().into_owned(),
        ));
        self.api_notice = Some(rust_i18n::t!("models.path_copied").into_owned());
        cx.notify();
    }
    pub(crate) fn export_logs_to_file(&self) {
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

    pub(crate) fn export_monitor_report(&self) {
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

    pub(crate) fn sync_gateway_metadata(&self, cx: &Context<Self>) {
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

    pub(crate) fn toggle_api_help(&mut self, cx: &mut Context<Self>) {
        self.api_help_open = !self.api_help_open;
        if self.api_help_open {
            self.api_runtime.spawn_help_refresh();
        }
        cx.notify();
    }

    pub(crate) fn start_api_alias_edit(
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

    pub(crate) fn open_workbench_alias_edit(&mut self, cx: &mut Context<Self>) {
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

    pub(crate) fn cancel_api_alias_edit(&mut self, cx: &mut Context<Self>) {
        self.api_alias_edit = None;
        self.api_notice = None;
        cx.notify();
    }

    pub(crate) fn save_api_alias(&mut self, hash: &str, cx: &mut Context<Self>) {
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

    pub(crate) fn toggle_api_auto_default(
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

    pub(crate) fn render_workbench_alias_row(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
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
    pub(crate) fn render_api_help_card(&self, cx: &mut Context<Self>) -> Card {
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

    pub(crate) fn reveal_log_file(&self) {
        reveal_in_file_manager(self.supervisor.log_file_path().to_path_buf());
    }
}
