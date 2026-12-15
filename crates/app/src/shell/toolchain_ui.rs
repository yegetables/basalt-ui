use basalt_core::GithubMirror;
use basalt_engines::toolchain::{
    CliAuthStatus, GITHUB_CREATE_TOKEN_URL, HF_CREATE_TOKEN_URL, ToolAvailability,
    plan_model_download,
};
use basalt_platform::dialog::open_url_in_browser;
use basalt_ui::components::{
    Button, ButtonSize, ButtonVariant, Card, SegmentOption, segmented_track,
};
use basalt_ui::theme;
use gpui::{
    AppContext, Context, InteractiveElement, ParentElement, StatefulInteractiveElement, Styled, div,
};

use crate::{
    BasaltShell, DragDownloadSource, DragSourcePreview, download_source_meta, setting_row,
};

impl BasaltShell {
    #[expect(
        clippy::too_many_lines,
        reason = "composes GitHub mirror switcher, CLI toolchain status rows, and fallback plan summary"
    )]
    pub(crate) fn render_mirrors_and_toolchain_card(&self, cx: &mut Context<Self>) -> Card {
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
}
