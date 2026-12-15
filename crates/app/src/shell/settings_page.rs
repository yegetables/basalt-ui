use basalt_core::{Language, ThemeMode};
use basalt_engines::app_updater::{APP_PROJECT_URL, APP_RELEASES_LATEST_URL};
use basalt_platform::dialog::open_url_in_browser;
use basalt_ui::components::{
    Button, ButtonSize, ButtonVariant, Card, SegmentOption, segmented_track,
};
use basalt_ui::theme;
use gpui::{Context, IntoElement, ParentElement, Styled, div};

use crate::{APP_VERSION, BasaltShell, setting_row};

impl BasaltShell {
    pub(crate) fn render_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let appearance_card = self.render_settings_appearance_card(cx);
        let gateway_card = self.render_settings_gateway_card(cx);
        let apikey_card = self.render_settings_apikey_card(cx);
        let python_card = self.render_settings_python_card(cx);
        let desktop_card = self.render_settings_desktop_card(cx);
        let updater_card = self.render_settings_updater_card(cx);
        let mirrors_toolchain_card = self.render_mirrors_and_toolchain_card(cx);
        let app_update_card = self.render_settings_app_update_card(cx);
        let about_card = Self::render_settings_about_card(cx);

        div()
            .flex()
            .flex_col()
            .gap(theme::s_20())
            .child(
                theme::type_page_title(div()).child(rust_i18n::t!("settings.title").into_owned()),
            )
            .child(appearance_card)
            .child(desktop_card)
            .child(updater_card)
            .child(app_update_card)
            .child(mirrors_toolchain_card)
            .child(gateway_card)
            .child(apikey_card)
            .child(python_card)
            .child(about_card)
    }

    pub(crate) fn render_settings_appearance_card(&self, cx: &mut Context<Self>) -> Card {
        let theme_options = [
            (ThemeMode::Light, "settings.theme_light", "seg-theme-light"),
            (ThemeMode::Dark, "settings.theme_dark", "seg-theme-dark"),
            (
                ThemeMode::Charcoal,
                "settings.theme_charcoal",
                "seg-theme-charcoal",
            ),
        ];

        let theme_segment =
            segmented_track().children(theme_options.into_iter().map(|(mode, label_key, id)| {
                let selected = self.settings.theme == mode;
                SegmentOption::new(id, rust_i18n::t!(label_key).into_owned(), selected).on_click(
                    cx.listener(move |this, _event, _window, cx| {
                        this.set_theme(mode, cx);
                    }),
                )
            }));

        let lang_options = [
            (Language::ZhCn, "settings.lang_zh", "seg-lang-zh"),
            (Language::En, "settings.lang_en", "seg-lang-en"),
        ];

        let lang_segment =
            segmented_track().children(lang_options.into_iter().map(|(lang, label_key, id)| {
                let selected = self.settings.language == lang;
                SegmentOption::new(id, rust_i18n::t!(label_key).into_owned(), selected).on_click(
                    cx.listener(move |this, _event, _window, cx| {
                        this.set_language(lang, cx);
                    }),
                )
            }));

        Card::new()
            .heading(rust_i18n::t!("settings.appearance_title").into_owned())
            .description(rust_i18n::t!("settings.appearance_desc").into_owned())
            .child(setting_row(
                rust_i18n::t!("settings.theme_label").into_owned(),
                theme_segment,
            ))
            .child(setting_row(
                rust_i18n::t!("settings.language_label").into_owned(),
                lang_segment,
            ))
    }

    pub(crate) fn render_settings_desktop_card(&self, cx: &mut Context<Self>) -> Card {
        let startup_segment = segmented_track()
            .child(
                SegmentOption::new(
                    "seg-startup-on",
                    rust_i18n::t!("settings.toggle_on").into_owned(),
                    self.settings.launch_at_startup,
                )
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.set_startup_enabled(true, cx);
                })),
            )
            .child(
                SegmentOption::new(
                    "seg-startup-off",
                    rust_i18n::t!("settings.toggle_off").into_owned(),
                    !self.settings.launch_at_startup,
                )
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.set_startup_enabled(false, cx);
                })),
            );

        let tray_segment = segmented_track()
            .child(
                SegmentOption::new(
                    "seg-tray-on",
                    rust_i18n::t!("settings.toggle_on").into_owned(),
                    self.settings.minimize_to_tray_on_close,
                )
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.set_close_to_tray(true, cx);
                })),
            )
            .child(
                SegmentOption::new(
                    "seg-tray-off",
                    rust_i18n::t!("settings.toggle_off").into_owned(),
                    !self.settings.minimize_to_tray_on_close,
                )
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.set_close_to_tray(false, cx);
                })),
            );

        Card::new()
            .heading(rust_i18n::t!("settings.desktop_title").into_owned())
            .description(rust_i18n::t!("settings.desktop_desc").into_owned())
            .child(setting_row(
                rust_i18n::t!("settings.startup_label").into_owned(),
                startup_segment,
            ))
            .child(setting_row(
                rust_i18n::t!("settings.close_to_tray_label").into_owned(),
                tray_segment,
            ))
    }

    pub(crate) fn render_settings_about_card(cx: &mut Context<Self>) -> Card {
        let app_version = APP_VERSION;
        Card::new()
            .heading(rust_i18n::t!("settings.about_title").into_owned())
            .description(rust_i18n::t!("settings.about_desc").into_owned())
            .child(setting_row(
                rust_i18n::t!("settings.about_version_label").into_owned(),
                theme::type_mono(div()).child(format!("v{app_version}")),
            ))
            .child(setting_row(
                rust_i18n::t!("settings.about_project_label").into_owned(),
                Button::new(
                    "btn-about-project",
                    rust_i18n::t!("settings.about_open_project").into_owned(),
                )
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Small)
                .on_click(cx.listener(|_this, _event, _window, _cx| {
                    open_url_in_browser(APP_PROJECT_URL);
                })),
            ))
            .child(setting_row(
                rust_i18n::t!("settings.about_releases_label").into_owned(),
                Button::new(
                    "btn-about-releases",
                    rust_i18n::t!("settings.about_open_releases").into_owned(),
                )
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Small)
                .on_click(cx.listener(|_this, _event, _window, _cx| {
                    open_url_in_browser(APP_RELEASES_LATEST_URL);
                })),
            ))
            .child(
                theme::type_caption(div())
                    .text_color(theme::text_muted())
                    .child(rust_i18n::t!("settings.about_license").into_owned()),
            )
    }
}
