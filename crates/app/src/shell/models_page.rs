use std::path::PathBuf;

use basalt_ui::components::{
    Button, ButtonSize, ButtonVariant, Card, SegmentOption, segmented_track,
};
use basalt_ui::theme;
use gpui::{Context, IntoElement, ParentElement, Styled, Window, div};

use crate::models_workspace::{
    DEFAULT_ESTIMATE_CONTEXT, ModelsFilter, ModelsSort, WorkspaceRow, derive_quantization,
    filter_and_sort, filter_counts, fmt_mib_gib, format_label, read_config_facts,
};
use crate::{BasaltShell, ModelsSubTab, workspace_stat_card};

impl BasaltShell {
    pub(crate) fn render_models(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let window_width = f32::from(window.bounds().size.width);

        let sub_tab_segment = segmented_track().children(
            [
                (ModelsSubTab::Local, "models.tab_local", "seg-models-local"),
                (ModelsSubTab::Hub, "models.tab_hub", "seg-models-hub"),
            ]
            .into_iter()
            .map(|(tab, label_key, id)| {
                let selected = self.models_sub_tab == tab;
                SegmentOption::new(id, rust_i18n::t!(label_key).into_owned(), selected).on_click(
                    cx.listener(move |this, _event, _window, cx| {
                        this.models_sub_tab = tab;
                        cx.notify();
                    }),
                )
            }),
        );

        let help_button = Button::new(
            "btn-settings-api-help",
            rust_i18n::t!("api_models.help_button").into_owned(),
        )
        .variant(if self.api_help_open {
            ButtonVariant::Primary
        } else {
            ButtonVariant::Standard
        })
        .size(ButtonSize::Small)
        .on_click(cx.listener(|this, _event, _window, cx| {
            this.toggle_api_help(cx);
        }));

        let header_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .w_full()
            .min_w_0()
            .gap(theme::s_8())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .child(
                        theme::type_page_title(div())
                            .child(rust_i18n::t!("models.title").into_owned()),
                    )
                    .child(
                        theme::type_caption(div())
                            .child(rust_i18n::t!("models.page_subtitle").into_owned()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme::s_8())
                    .child(div().flex_shrink_0().child(sub_tab_segment))
                    .child(div().flex_shrink_0().child(help_button)),
            );

        let mut root = div().flex().flex_col().gap(theme::s_16()).child(header_row);

        if self.models_sub_tab == ModelsSubTab::Hub {
            return root.child(self.hub_pane.clone());
        }

        // --- Stats strip + workspace (list | inspector) -----------------------------------
        let rows = self.workspace_rows();
        root = root.child(self.render_workspace_stats(&rows));

        let inspector = self.render_workspace_inspector(&rows, cx);
        if window_width <= 1080.0 {
            // Narrow windows stack the inspector below the list; rows only switch to the
            // two-line layout at <=720.
            root = root
                .child(self.render_workspace_list(&rows, window_width <= 720.0, cx))
                .child(inspector);
        } else {
            root = root.child(
                div()
                    .flex()
                    .flex_row()
                    .items_start()
                    .w_full()
                    .min_w_0()
                    .gap(theme::s_12())
                    .child(
                        self.render_workspace_list(&rows, false, cx)
                            .flex_1()
                            .min_w_0(),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(theme::inspector_w())
                            .child(inspector),
                    ),
            );
        }

        // --- Model sources & scan (collapsible) -------------------------------------------
        root = root.child(self.render_models_source_card(cx));

        if self.api_help_open {
            root = root.child(self.render_api_help_card(cx).into_any_element());
        }
        root
    }

    /// Joins the persisted model library with API index rows, per-model presets, config-file
    /// facts, pins, and hardware facts into display rows for the workspace list.
    pub(crate) fn workspace_rows(&self) -> Vec<WorkspaceRow> {
        let library = self.library_model_entries();
        let api_rows = self.api_runtime.ui_rows();
        let hardware = self.telemetry.lock().hardware.clone();
        let free_vram_mib: u64 = hardware.gpus.iter().map(|gpu| gpu.free_vram_mib).sum();
        let total_vram_mib: u64 = hardware.gpus.iter().map(|gpu| gpu.total_vram_mib).sum();
        let pinned = &self.settings.pinned_models;

        let mut cache = self.config_facts_cache.lock();
        let mut rows = Vec::with_capacity(library.len());
        for model in library {
            let api = api_rows.iter().find(|row| {
                row.path
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&model.path.to_string_lossy())
            });
            let default_preset = self
                .presets
                .default_preset_name(&model.path)
                .map(str::to_owned);
            let preset_names = self
                .presets
                .presets_for_model(&model.path)
                .iter()
                .map(|preset| preset.name.clone())
                .collect();
            let bound_config = default_preset
                .as_deref()
                .and_then(|name| self.presets.find_preset(&model.path, name))
                .and_then(|preset| preset.config_path.as_deref())
                .map(PathBuf::from);
            let facts = bound_config
                .as_deref()
                .and_then(|path| read_config_facts(path, &mut cache));
            let context_len = facts
                .as_ref()
                .and_then(|facts| facts.max_context)
                .unwrap_or(DEFAULT_ESTIMATE_CONTEXT);
            let estimate = basalt_hub::vram::estimate_fit(
                model.size_bytes,
                context_len,
                free_vram_mib,
                hardware.available_ram_mib,
            );
            rows.push(WorkspaceRow {
                path: model.path.clone(),
                name: model.name.clone(),
                size_bytes: model.size_bytes,
                format: format_label(&model.path),
                quant: derive_quantization(&model.name),
                alias: api
                    .map(|row| row.alias.clone())
                    .filter(|alias| !alias.trim().is_empty()),
                hash: api.map(|row| row.hash.clone()),
                is_running: api.is_some_and(|row| row.is_running),
                is_loading: api.is_some_and(|row| row.is_loading),
                is_auto_default: api.is_some_and(|row| row.is_auto_default),
                last_success_unix_ms: api.map_or(0, |row| row.last_success_unix_ms),
                pinned: pinned
                    .iter()
                    .any(|entry| entry.eq_ignore_ascii_case(&model.path.to_string_lossy())),
                facts,
                bound_config,
                preset_names,
                default_preset,
                est_total_mib: estimate.total_mib,
                total_vram_mib,
            });
        }
        rows
    }

    /// Renders the four-stat summary strip above the workspace list.
    pub(crate) fn render_workspace_stats(&self, rows: &[WorkspaceRow]) -> impl IntoElement {
        let counts = filter_counts(rows);
        let vram_text = {
            let (gpus_empty, free_vram_mib) = {
                let hardware = self.telemetry.lock();
                (
                    hardware.hardware.gpus.is_empty(),
                    hardware
                        .hardware
                        .gpus
                        .iter()
                        .map(|gpu| gpu.free_vram_mib)
                        .sum::<u64>(),
                )
            };
            if gpus_empty {
                "\u{2014}".to_owned()
            } else {
                format!("{} GiB", fmt_mib_gib(free_vram_mib))
            }
        };
        let default_count = rows.iter().filter(|row| row.is_auto_default).count();
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .w_full()
            .min_w_0()
            .gap(theme::s_8())
            .child(workspace_stat_card(
                &rust_i18n::t!("models.stats_total"),
                counts[0].to_string(),
            ))
            .child(workspace_stat_card(
                &rust_i18n::t!("models.stats_running"),
                counts[1].to_string(),
            ))
            .child(workspace_stat_card(
                &rust_i18n::t!("models.stats_default"),
                default_count.to_string(),
            ))
            .child(workspace_stat_card(
                &rust_i18n::t!("models.stats_vram"),
                vram_text,
            ))
    }
    /// Renders the search / filter / sort toolbar plus the model row list. When `stacked` is
    /// true (windows <=720 wide) each row uses the two-line layout with actions below the meta.
    #[expect(
        clippy::too_many_lines,
        reason = "composes the workspace toolbar, filter chips, and per-row start/pin controls"
    )]
    pub(crate) fn render_workspace_list(
        &self,
        rows: &[WorkspaceRow],
        stacked: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let query = self.models_search_query.clone();
        let visible = filter_and_sort(rows, &query, self.models_filter, self.models_sort);
        let counts = filter_counts(rows);

        let filter_chip =
            |label: String, count: usize, filter: ModelsFilter, active: bool, id: &'static str| {
                let selected = active;
                Button::new(id, format!("{label} ({count})"))
                    .variant(if selected {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Standard
                    })
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.models_filter = filter;
                        cx.notify();
                    }))
            };
        let filter_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(theme::s_6())
            .child(filter_chip(
                rust_i18n::t!("models.filter_all").into_owned(),
                counts[0],
                ModelsFilter::All,
                self.models_filter == ModelsFilter::All,
                "btn-ws-filter-all",
            ))
            .child(filter_chip(
                rust_i18n::t!("models.filter_running").into_owned(),
                counts[1],
                ModelsFilter::Running,
                self.models_filter == ModelsFilter::Running,
                "btn-ws-filter-running",
            ))
            .child(filter_chip(
                rust_i18n::t!("models.filter_vision").into_owned(),
                counts[2],
                ModelsFilter::Vision,
                self.models_filter == ModelsFilter::Vision,
                "btn-ws-filter-vision",
            ))
            .child(filter_chip(
                rust_i18n::t!("models.filter_mtp").into_owned(),
                counts[3],
                ModelsFilter::Mtp,
                self.models_filter == ModelsFilter::Mtp,
                "btn-ws-filter-mtp",
            ))
            .child(filter_chip(
                rust_i18n::t!("models.filter_pinned").into_owned(),
                counts[4],
                ModelsFilter::Pinned,
                self.models_filter == ModelsFilter::Pinned,
                "btn-ws-filter-pinned",
            ));

        let sort_segment = segmented_track().children(
            [
                (ModelsSort::Name, "models.sort_name", "seg-ws-sort-name"),
                (ModelsSort::Fit, "models.sort_fit", "seg-ws-sort-fit"),
                (ModelsSort::Size, "models.sort_size", "seg-ws-sort-size"),
            ]
            .into_iter()
            .map(|(sort, label_key, id)| {
                let selected = self.models_sort == sort;
                SegmentOption::new(id, rust_i18n::t!(label_key).into_owned(), selected).on_click(
                    cx.listener(move |this, _event, _window, cx| {
                        this.models_sort = sort;
                        cx.notify();
                    }),
                )
            }),
        );

        let toolbar = div()
            .flex()
            .flex_col()
            .gap(theme::s_6())
            .w_full()
            .min_w_0()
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
                            .flex_1()
                            .min_w(theme::inspector_w() * 0.5)
                            .child(self.models_search_input.clone()),
                    )
                    .child(
                        div().flex_shrink_0().child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(theme::s_4())
                                .child(
                                    theme::type_caption(div())
                                        .child(rust_i18n::t!("models.sort_label").into_owned()),
                                )
                                .child(sort_segment),
                        ),
                    ),
            )
            .child(filter_row);

        let mut list = div()
            .flex()
            .flex_col()
            .gap(theme::s_8())
            .w_full()
            .min_w_0()
            .child(toolbar);

        if rows.is_empty() {
            list = list.child(
                Card::new().child(
                    theme::type_dense(div())
                        .whitespace_normal()
                        .child(rust_i18n::t!("models.library_empty").into_owned()),
                ),
            );
            return list;
        }

        if visible.is_empty() {
            list = list.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(theme::s_8())
                    .w_full()
                    .min_w_0()
                    .p(theme::s_12())
                    .child(
                        theme::type_dense(div())
                            .whitespace_normal()
                            .child(rust_i18n::t!("models.empty_filtered").into_owned()),
                    )
                    .child(
                        div().flex_shrink_0().child(
                            Button::new(
                                "btn-ws-clear-filters",
                                rust_i18n::t!("models.clear_filters").into_owned(),
                            )
                            .variant(ButtonVariant::Standard)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    this.models_filter = ModelsFilter::All;
                                    this.models_search_query.clear();
                                    this.models_search_input.update(cx, |input, cx| {
                                        input.set_text(String::new(), cx);
                                    });
                                    cx.notify();
                                },
                            )),
                        ),
                    ),
            );
            return list;
        }

        for idx in visible {
            list = list.child(self.render_workspace_row(&rows[idx], stacked, cx));
        }

        list.child(
            theme::type_caption(div())
                .whitespace_normal()
                .child(rust_i18n::t!("models.list_hint").into_owned()),
        )
    }
}
