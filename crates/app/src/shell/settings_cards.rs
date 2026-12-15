use std::path::PathBuf;

use basalt_core::PypiMirror;
use basalt_engines::app_updater::APP_RELEASES_LATEST_URL;
use basalt_engines::python_env::{UvSource, resolve_uv};
use basalt_engines::updater::{UpdateLayout, detect_update_layout};
use basalt_platform::dialog::open_url_in_browser;
use basalt_ui::components::{
    Button, ButtonSize, ButtonVariant, Card, SegmentOption, segmented_track,
};
use basalt_ui::theme;
use gpui::{Context, ParentElement, Styled, div};

use crate::{APP_VERSION, BasaltShell, monitor, setting_row};

impl BasaltShell {
    #[expect(clippy::too_many_lines, reason = "composed GPUI gateway settings card")]
    pub(crate) fn render_settings_gateway_card(&self, cx: &mut Context<Self>) -> Card {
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
        gateway_card
    }

    #[expect(clippy::too_many_lines, reason = "composed GPUI API key settings card")]
    pub(crate) fn render_settings_apikey_card(&self, cx: &mut Context<Self>) -> Card {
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
        apikey_card
    }

    #[expect(clippy::too_many_lines, reason = "composed GPUI Python settings card")]
    pub(crate) fn render_settings_python_card(&self, cx: &mut Context<Self>) -> Card {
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

        Card::new()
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
            )
    }

    #[expect(
        clippy::too_many_lines,
        reason = "composed GPUI engine updater settings card"
    )]
    pub(crate) fn render_settings_updater_card(&self, cx: &mut Context<Self>) -> Card {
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
        updater_card
    }

    #[expect(
        clippy::too_many_lines,
        reason = "composed GPUI app updater settings card"
    )]
    pub(crate) fn render_settings_app_update_card(&self, cx: &mut Context<Self>) -> Card {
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
        app_update_card
    }
}
