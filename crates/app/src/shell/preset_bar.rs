use basalt_ui::components::{Button, ButtonSize, ButtonVariant};
use basalt_ui::theme;
use gpui::{Context, IntoElement, ParentElement, Styled, div};

use crate::BasaltShell;

impl BasaltShell {
    #[expect(
        clippy::too_many_lines,
        reason = "renders Unsloth-style inline preset selector, naming bar, and popover list"
    )]
    pub(crate) fn render_preset_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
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
}
