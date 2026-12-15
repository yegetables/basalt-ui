use std::path::PathBuf;

use basalt_engines::supervisor::EngineStatus;
use basalt_ui::components::{Button, ButtonSize, ButtonVariant, Card};
use basalt_ui::theme;
use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement, Styled,
    div,
};

use crate::models_workspace::{WorkspaceRow, fmt_gib};
use crate::{BasaltShell, WorkspaceAction};

impl BasaltShell {
    /// Renders one model row: selection target plus inline start/stop and pin buttons.
    #[expect(
        clippy::too_many_lines,
        reason = "composes badges, meta line, and guarded action buttons for one model row"
    )]
    pub(crate) fn render_workspace_row(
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
    pub(crate) fn render_models_source_card(&self, cx: &mut Context<Self>) -> Card {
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
}
