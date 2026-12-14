//! Dual-mode Basalt JSON config editor (Structured Form + Raw JSON view).
//!
//! Uses [`EditableBasaltConfig`] so unknown or advanced keys in user config files are preserved
//! verbatim across saves.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use basalt_engines::basalt_config::EditableBasaltConfig;
use basalt_platform::dialog::open_in_default_editor;
use basalt_ui::components::{
    Button, ButtonSize, ButtonVariant, Card, SegmentOption, segmented_track,
};
use basalt_ui::text_input::TextInput;
use basalt_ui::theme;
use gpui::{
    AppContext, ClipboardItem, Context, Entity, IntoElement, ParentElement, Render, Styled, Window,
    div,
};
use parking_lot::Mutex;

/// Active view inside [`ConfigEditorPane`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ConfigEditorMode {
    /// Typed form for common Basalt v2 knobs.
    #[default]
    Form,
    /// Pretty-printed raw JSON inspection and clipboard/editor roundtrip.
    Json,
}

/// Detected GPU summary shown inside the GPU selector dropdown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GpuChoice {
    /// `nvidia-smi` GPU index (`0`, `1`, ...).
    pub index: u32,
    /// Human-readable GPU model name.
    pub name: String,
    /// Total VRAM in MiB.
    pub vram_total_mib: u64,
}

/// Which compact dropdown inside the structured config form is currently expanded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfigDropdown {
    Gpu,
    GpuMode,
    Kv,
    Drafter,
    Vision,
    ReasoningEffort,
    FitMaxTokens,
    MmapExperts,
    ResidentExperts,
}

/// Interactive dual-mode editor for a Basalt v2 JSON config file.
pub(crate) struct ConfigEditorPane {
    path: Option<PathBuf>,
    config: EditableBasaltConfig,
    mode: ConfigEditorMode,
    open_dropdown: Option<ConfigDropdown>,
    gpus: Vec<GpuChoice>,
    alias_input: Entity<TextInput>,
    gpu_input: Entity<TextInput>,
    max_context_input: Entity<TextInput>,
    prefill_input: Entity<TextInput>,
    expert_cache_input: Entity<TextInput>,
    resident_budget_input: Entity<TextInput>,
    reasoning_budget_input: Entity<TextInput>,
    temperature_input: Entity<TextInput>,
    top_p_input: Entity<TextInput>,
    top_k_input: Entity<TextInput>,
    min_p_input: Entity<TextInput>,
    rep_penalty_input: Entity<TextInput>,
    json_patch_input: Entity<TextInput>,
    alias_events: Arc<Mutex<Vec<crate::api_models::ConfigAliasChange>>>,
    notice: Option<String>,
    closed: bool,
}

impl ConfigEditorPane {
    /// Creates an empty, closed editor entity.
    #[expect(
        clippy::similar_names,
        reason = "top_p and top_k are standard LLM sampling parameter names"
    )]
    pub(crate) fn new(
        alias_events: Arc<Mutex<Vec<crate::api_models::ConfigAliasChange>>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mk = |id: &'static str, placeholder: String, cx: &mut Context<Self>| {
            cx.new(|cx| TextInput::new(id, String::new(), placeholder, cx))
        };
        let alias_input = mk(
            "cfg-input-alias",
            rust_i18n::t!("config_editor.alias_placeholder").into_owned(),
            cx,
        );
        let gpu_input = mk(
            "cfg-input-gpu",
            rust_i18n::t!("config_editor.gpu_placeholder").into_owned(),
            cx,
        );
        let max_context_input = mk(
            "cfg-input-max-ctx",
            rust_i18n::t!("config_editor.max_ctx_placeholder").into_owned(),
            cx,
        );
        let prefill_input = mk("cfg-input-prefill", "e.g. 8192 / 16384".to_owned(), cx);
        let expert_cache_input = mk(
            "cfg-input-expert-cache",
            rust_i18n::t!("config_editor.expert_cache_placeholder").into_owned(),
            cx,
        );
        let resident_budget_input = mk("cfg-input-resident-gib", "auto / GiB".to_owned(), cx);
        let reasoning_budget_input = mk("cfg-input-reason-budget", "0 / 2048".to_owned(), cx);
        let temperature_input = mk("cfg-input-temp", "0.6".to_owned(), cx);
        let top_p_input = mk("cfg-input-top-p", "0.95".to_owned(), cx);
        let top_k_input = mk("cfg-input-top-k", "20".to_owned(), cx);
        let min_p_input = mk("cfg-input-min-p", "0.0".to_owned(), cx);
        let rep_penalty_input = mk("cfg-input-rep-pen", "1.0".to_owned(), cx);
        let json_patch_input = mk(
            "cfg-input-json-raw",
            rust_i18n::t!("config_editor.json_input_placeholder").into_owned(),
            cx,
        );
        Self {
            path: None,
            config: EditableBasaltConfig::default_for_model(None),
            mode: ConfigEditorMode::Form,
            open_dropdown: None,
            gpus: Vec::new(),
            alias_input,
            gpu_input,
            max_context_input,
            prefill_input,
            expert_cache_input,
            resident_budget_input,
            reasoning_budget_input,
            temperature_input,
            top_p_input,
            top_k_input,
            min_p_input,
            rep_penalty_input,
            json_patch_input,
            alias_events,
            notice: None,
            closed: true,
        }
    }

    /// Updates the alias shown by the editor when the shared alias store changes elsewhere.
    pub(crate) fn sync_external_alias(&mut self, path: &Path, alias: &str, cx: &mut Context<Self>) {
        if self.closed || self.path.as_deref() != Some(path) {
            return;
        }
        if self.config.alias != alias {
            alias.clone_into(&mut self.config.alias);
            self.alias_input.update(cx, |input, cx| {
                input.set_text(alias.to_owned(), cx);
            });
            cx.notify();
        }
    }

    /// Updates the detected GPU inventory shown in the GPU selector dropdown.
    pub(crate) fn set_gpus(&mut self, gpus: Vec<GpuChoice>, cx: &mut Context<Self>) {
        if self.gpus != gpus {
            self.gpus = gpus;
            cx.notify();
        }
    }

    /// Returns whether the editor panel is currently visible.
    #[must_use]
    pub(crate) const fn is_open(&self) -> bool {
        !self.closed && self.path.is_some()
    }

    /// Loads `path` into the editor (creating a starter config if the file does not exist yet)
    /// and opens the panel.
    pub(crate) fn open_file(
        &mut self,
        path: PathBuf,
        selected_model: Option<&Path>,
        cx: &mut Context<Self>,
    ) {
        let loaded = if path.is_file() {
            EditableBasaltConfig::load_from_path(&path)
        } else {
            Ok(EditableBasaltConfig::default_for_model(selected_model))
        };
        match loaded {
            Ok(cfg) => {
                self.path = Some(path);
                self.config = cfg;
                self.sync_inputs_from_config(cx);
                self.closed = false;
                self.open_dropdown = None;
                self.notice = None;
            }
            Err(err) => {
                self.path = Some(path);
                self.closed = false;
                self.notice = Some(err);
            }
        }
        cx.notify();
    }

    /// Closes the editor panel without discarding the file on disk.
    pub(crate) fn close(&mut self, cx: &mut Context<Self>) {
        self.closed = true;
        self.open_dropdown = None;
        cx.notify();
    }

    fn toggle_dropdown(&mut self, target: ConfigDropdown, cx: &mut Context<Self>) {
        self.open_dropdown = if self.open_dropdown == Some(target) {
            None
        } else {
            Some(target)
        };
        cx.notify();
    }

    fn sync_inputs_from_config(&mut self, cx: &mut Context<Self>) {
        let pairs = [
            (&self.alias_input, self.config.alias.clone()),
            (&self.gpu_input, self.config.gpu.clone()),
            (&self.max_context_input, self.config.max_context.clone()),
            (&self.prefill_input, self.config.prefill.clone()),
            (&self.expert_cache_input, self.config.expert_cache.clone()),
            (
                &self.resident_budget_input,
                self.config.resident_budget_gib.clone(),
            ),
            (
                &self.reasoning_budget_input,
                self.config.reasoning_budget_tokens.clone(),
            ),
            (&self.temperature_input, self.config.temperature.clone()),
            (&self.top_p_input, self.config.top_p.clone()),
            (&self.top_k_input, self.config.top_k.clone()),
            (&self.min_p_input, self.config.min_p.clone()),
            (
                &self.rep_penalty_input,
                self.config.repetition_penalty.clone(),
            ),
        ];
        for (entity, val) in pairs {
            entity.update(cx, |i, cx| i.set_text(val, cx));
        }
    }

    fn sync_config_from_inputs(&mut self, cx: &Context<Self>) {
        self.config.alias = self.alias_input.read(cx).text().trim().to_owned();
        self.config.gpu = self.gpu_input.read(cx).text().trim().to_owned();
        self.config.max_context = self.max_context_input.read(cx).text().trim().to_owned();
        self.config.prefill = self.prefill_input.read(cx).text().trim().to_owned();
        self.config.expert_cache = self.expert_cache_input.read(cx).text().trim().to_owned();
        self.config.resident_budget_gib =
            self.resident_budget_input.read(cx).text().trim().to_owned();
        self.config.reasoning_budget_tokens = self
            .reasoning_budget_input
            .read(cx)
            .text()
            .trim()
            .to_owned();
        self.config.temperature = self.temperature_input.read(cx).text().trim().to_owned();
        self.config.top_p = self.top_p_input.read(cx).text().trim().to_owned();
        self.config.top_k = self.top_k_input.read(cx).text().trim().to_owned();
        self.config.min_p = self.min_p_input.read(cx).text().trim().to_owned();
        self.config.repetition_penalty = self.rep_penalty_input.read(cx).text().trim().to_owned();
    }

    fn save_to_disk(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.path.clone() else {
            return;
        };
        if self.mode == ConfigEditorMode::Form {
            self.sync_config_from_inputs(cx);
        }
        match self.config.save_to_path(&path) {
            Ok(()) => {
                self.alias_events
                    .lock()
                    .push(crate::api_models::ConfigAliasChange {
                        config_path: path.clone(),
                        alias: self.config.alias.clone(),
                    });
                self.notice = Some(format!(
                    "{} {}",
                    rust_i18n::t!("config_editor.saved_notice"),
                    path.display()
                ));
            }
            Err(err) => {
                self.notice = Some(err);
            }
        }
        cx.notify();
    }

    fn apply_json_text(&mut self, raw: &str, cx: &mut Context<Self>) {
        match EditableBasaltConfig::from_json_str(raw) {
            Ok(parsed) => {
                self.config = parsed;
                self.sync_inputs_from_config(cx);
                self.json_patch_input
                    .update(cx, |i, cx| i.set_text(String::new(), cx));
                self.notice = Some(rust_i18n::t!("config_editor.json_applied").into_owned());
            }
            Err(err) => {
                self.notice = Some(err);
            }
        }
        cx.notify();
    }

    fn reload_from_disk(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.path.clone() else {
            return;
        };
        match EditableBasaltConfig::load_from_path(&path) {
            Ok(cfg) => {
                self.config = cfg;
                self.sync_inputs_from_config(cx);
                self.alias_events
                    .lock()
                    .push(crate::api_models::ConfigAliasChange {
                        config_path: path.clone(),
                        alias: self.config.alias.clone(),
                    });
                self.notice = Some(rust_i18n::t!("config_editor.reloaded_notice").into_owned());
            }
            Err(err) => {
                self.notice = Some(err);
            }
        }
        cx.notify();
    }

    #[expect(
        clippy::too_many_lines,
        reason = "renders structured Basalt v2 form inputs and compact dropdown selectors"
    )]
    fn render_form(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let auto_label = rust_i18n::t!("config_editor.auto_value").into_owned();
        let off_label = rust_i18n::t!("config_editor.off_value").into_owned();

        let gpu_dropdown = self.render_gpu_dropdown(cx);

        let gpu_mode_dropdown = self.render_string_dropdown(
            "cfg-dd-gpumode",
            "gpu-mode".to_owned(),
            ConfigDropdown::GpuMode,
            &self.config.gpu_mode,
            &[
                ("", auto_label.as_str()),
                ("peer", "peer"),
                ("split", "split"),
                ("tensor", "tensor"),
                ("pool", "pool"),
            ],
            |this, val| this.config.gpu_mode = val,
            cx,
        );

        let kv_dropdown = self.render_string_dropdown(
            "cfg-dd-kv",
            rust_i18n::t!("models.kv_label").into_owned(),
            ConfigDropdown::Kv,
            &self.config.kv,
            &[
                ("", auto_label.as_str()),
                ("fp16", "fp16"),
                ("int8", "int8"),
                ("fp8", "fp8"),
                ("nvfp4", "nvfp4"),
                ("k8v4", "k8v4"),
                ("k8v5", "k8v5"),
            ],
            |this, val| this.config.kv = val,
            cx,
        );

        let drafter_dropdown = self.render_string_dropdown(
            "cfg-dd-drafter",
            rust_i18n::t!("models.drafter_label").into_owned(),
            ConfigDropdown::Drafter,
            &self.config.drafter,
            &[
                ("", auto_label.as_str()),
                ("mtp", "mtp"),
                ("dflash2", "dflash2"),
                ("dmtp", "dmtp"),
            ],
            |this, val| this.config.drafter = val,
            cx,
        );

        let vision_dropdown = self.render_string_dropdown(
            "cfg-dd-vision",
            rust_i18n::t!("models.vision_label").into_owned(),
            ConfigDropdown::Vision,
            &self.config.vision,
            &[
                ("", off_label.as_str()),
                ("dynamic", "dynamic"),
                ("cpu", "cpu"),
            ],
            |this, val| this.config.vision = val,
            cx,
        );

        let effort_dropdown = self.render_string_dropdown(
            "cfg-dd-effort",
            rust_i18n::t!("chat.effort_label").into_owned(),
            ConfigDropdown::ReasoningEffort,
            &self.config.reasoning_effort,
            &[
                ("", auto_label.as_str()),
                ("none", "none"),
                ("low", "low"),
                ("medium", "medium"),
                ("high", "high"),
                ("xhigh", "xhigh"),
                ("max", "max"),
            ],
            |this, val| this.config.reasoning_effort = val,
            cx,
        );

        let fit_dropdown = self.render_bool_dropdown(
            "cfg-dd-fit",
            "fit-max-tokens".to_owned(),
            ConfigDropdown::FitMaxTokens,
            self.config.fit_max_tokens,
            |this, val| this.config.fit_max_tokens = val,
            cx,
        );

        let mmap_dropdown = self.render_bool_dropdown(
            "cfg-dd-mmap",
            "mmap-experts".to_owned(),
            ConfigDropdown::MmapExperts,
            self.config.mmap_experts,
            |this, val| this.config.mmap_experts = val,
            cx,
        );

        let resident_dropdown = self.render_bool_dropdown(
            "cfg-dd-resident",
            "resident-experts".to_owned(),
            ConfigDropdown::ResidentExperts,
            self.config.resident_experts,
            |this, val| this.config.resident_experts = val,
            cx,
        );

        div()
            .flex()
            .flex_col()
            .gap(theme::s_12())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(theme::s_8())
                    .w_full()
                    .min_w_0()
                    .child(field_box(
                        rust_i18n::t!("config_editor.max_ctx_label").into_owned(),
                        self.max_context_input.clone(),
                    ))
                    .child(field_box("prefill".to_owned(), self.prefill_input.clone()))
                    .child(field_box(
                        rust_i18n::t!("config_editor.expert_cache_label").into_owned(),
                        self.expert_cache_input.clone(),
                    ))
                    .child(field_box(
                        "resident-budget-gib".to_owned(),
                        self.resident_budget_input.clone(),
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(theme::s_8())
                    .w_full()
                    .min_w_0()
                    .child(field_box(
                        rust_i18n::t!("config_editor.alias_label").into_owned(),
                        self.alias_input.clone(),
                    ))
                    .child(field_box(
                        rust_i18n::t!("config_editor.gpu_label").into_owned(),
                        self.gpu_input.clone(),
                    ))
                    .child(field_box(
                        "reasoning-budget-tokens".to_owned(),
                        self.reasoning_budget_input.clone(),
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_start()
                    .gap(theme::s_12())
                    .w_full()
                    .min_w_0()
                    .child(gpu_dropdown)
                    .child(gpu_mode_dropdown)
                    .child(kv_dropdown)
                    .child(drafter_dropdown)
                    .child(vision_dropdown)
                    .child(effort_dropdown)
                    .child(fit_dropdown)
                    .child(mmap_dropdown)
                    .child(resident_dropdown),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(theme::s_8())
                    .w_full()
                    .min_w_0()
                    .child(field_box(
                        "temperature".to_owned(),
                        self.temperature_input.clone(),
                    ))
                    .child(field_box("top-p".to_owned(), self.top_p_input.clone()))
                    .child(field_box("top-k".to_owned(), self.top_k_input.clone()))
                    .child(field_box("min-p".to_owned(), self.min_p_input.clone()))
                    .child(field_box(
                        "repetition-penalty".to_owned(),
                        self.rep_penalty_input.clone(),
                    )),
            )
    }

    fn render_gpu_dropdown(&self, cx: &mut Context<Self>) -> gpui::Div {
        let is_open = self.open_dropdown == Some(ConfigDropdown::Gpu);
        let current = self.gpu_input.read(cx).text().trim().to_owned();
        let auto_label = rust_i18n::t!("config_editor.auto_value").into_owned();
        let current_display = if current.is_empty() {
            auto_label.clone()
        } else if current.eq_ignore_ascii_case("all") {
            rust_i18n::t!("config_editor.gpu_all").into_owned()
        } else if let Ok(idx) = current.parse::<u32>()
            && let Some(gpu) = self.gpus.iter().find(|g| g.index == idx)
        {
            let gib = gpu.vram_total_mib as f64 / 1024.0;
            format!("{idx} · {} ({gib:.0}G)", gpu.name)
        } else {
            current.clone()
        };

        let mut col = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(theme::s_4())
            .child(
                theme::type_detail(div())
                    .child(rust_i18n::t!("config_editor.gpu_picker_label").into_owned()),
            )
            .child(
                div().flex().items_center().child(
                    Button::new("cfg-dd-gpu-trigger", format!("{current_display} ▾"))
                        .variant(if is_open {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Standard
                        })
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.toggle_dropdown(ConfigDropdown::Gpu, cx);
                        })),
                ),
            );

        if is_open {
            let mut choices: Vec<(String, String)> = vec![(String::new(), auto_label)];
            for gpu in &self.gpus {
                let gib = gpu.vram_total_mib as f64 / 1024.0;
                choices.push((
                    gpu.index.to_string(),
                    format!("GPU {} · {} ({gib:.1} GiB)", gpu.index, gpu.name),
                ));
            }
            if self.gpus.len() > 1 {
                choices.push((
                    "all".to_owned(),
                    rust_i18n::t!("config_editor.gpu_all").into_owned(),
                ));
            }

            let mut menu = div()
                .flex()
                .flex_col()
                .gap(theme::s_2())
                .p(theme::s_6())
                .bg(theme::wash())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_8());
            for (idx, (val, label)) in choices.into_iter().enumerate() {
                let selected = current.eq_ignore_ascii_case(&val);
                let prefix = if selected { "✓ " } else { "   " };
                menu = menu.child(
                    Button::new(format!("cfg-dd-gpu-opt-{idx}"), format!("{prefix}{label}"))
                        .variant(if selected {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Subtle
                        })
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            this.config.gpu.clone_from(&val);
                            let next = val.clone();
                            this.gpu_input.update(cx, |i, cx| i.set_text(next, cx));
                            this.open_dropdown = None;
                            cx.notify();
                        })),
                );
            }
            col = col.child(menu);
        }

        col
    }

    fn render_string_dropdown(
        &self,
        id_prefix: &str,
        label: String,
        kind: ConfigDropdown,
        current: &str,
        options: &[(&str, &str)],
        apply: fn(&mut Self, String),
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let is_open = self.open_dropdown == Some(kind);
        let current_display = options
            .iter()
            .find(|(val, _)| val.eq_ignore_ascii_case(current))
            .map_or_else(|| current.to_owned(), |(_, text)| (*text).to_owned());

        let mut col = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(theme::s_4())
            .child(theme::type_detail(div()).child(label))
            .child(
                div().flex().items_center().child(
                    Button::new(
                        format!("{id_prefix}-trigger"),
                        format!("{current_display} ▾"),
                    )
                    .variant(if is_open {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Standard
                    })
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.toggle_dropdown(kind, cx);
                    })),
                ),
            );

        if is_open {
            let mut menu = div()
                .flex()
                .flex_col()
                .gap(theme::s_2())
                .p(theme::s_6())
                .bg(theme::wash())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_8());
            for (idx, (val, text)) in options.iter().enumerate() {
                let selected = val.eq_ignore_ascii_case(current);
                let prefix = if selected { "✓ " } else { "   " };
                let owned_val = (*val).to_owned();
                menu = menu.child(
                    Button::new(format!("{id_prefix}-opt-{idx}"), format!("{prefix}{text}"))
                        .variant(if selected {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Subtle
                        })
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            apply(this, owned_val.clone());
                            this.open_dropdown = None;
                            cx.notify();
                        })),
                );
            }
            col = col.child(menu);
        }

        col
    }

    fn render_bool_dropdown(
        &self,
        id_prefix: &str,
        label: String,
        kind: ConfigDropdown,
        current: Option<bool>,
        apply: fn(&mut Self, Option<bool>),
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let is_open = self.open_dropdown == Some(kind);
        let auto_label = rust_i18n::t!("config_editor.auto_value").into_owned();
        let current_display = match current {
            None => auto_label.clone(),
            Some(true) => "true".to_owned(),
            Some(false) => "false".to_owned(),
        };

        let mut col = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(theme::s_4())
            .child(theme::type_detail(div()).child(label))
            .child(
                div().flex().items_center().child(
                    Button::new(
                        format!("{id_prefix}-trigger"),
                        format!("{current_display} ▾"),
                    )
                    .variant(if is_open {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Standard
                    })
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.toggle_dropdown(kind, cx);
                    })),
                ),
            );

        if is_open {
            let choices: [(Option<bool>, String); 3] = [
                (None, auto_label),
                (Some(true), "true".to_owned()),
                (Some(false), "false".to_owned()),
            ];
            let mut menu = div()
                .flex()
                .flex_col()
                .gap(theme::s_2())
                .p(theme::s_6())
                .bg(theme::wash())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_8());
            for (idx, (val, text)) in choices.into_iter().enumerate() {
                let selected = current == val;
                let prefix = if selected { "✓ " } else { "   " };
                menu = menu.child(
                    Button::new(format!("{id_prefix}-opt-{idx}"), format!("{prefix}{text}"))
                        .variant(if selected {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Subtle
                        })
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            apply(this, val);
                            this.open_dropdown = None;
                            cx.notify();
                        })),
                );
            }
            col = col.child(menu);
        }

        col
    }

    #[expect(
        clippy::too_many_lines,
        reason = "renders raw JSON preview, clipboard actions, and direct patch input"
    )]
    fn render_json(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let pretty = self.config.to_pretty_json();
        let copy_payload = pretty.clone();

        let mut json_preview = div()
            .flex()
            .flex_col()
            .gap(theme::s_2())
            .p(theme::s_12())
            .bg(theme::wash())
            .border(theme::border_1())
            .border_color(theme::line())
            .rounded(theme::r_8());
        for line in pretty.lines() {
            json_preview = json_preview.child(theme::type_mono(div()).child(line.to_owned()));
        }

        let tools = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(theme::s_6())
            .child(
                Button::new(
                    "cfg-json-copy",
                    rust_i18n::t!("config_editor.copy_json").into_owned(),
                )
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Small)
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy_payload.clone()));
                    this.notice = Some(rust_i18n::t!("config_editor.copied_json").into_owned());
                    cx.notify();
                })),
            )
            .child(
                Button::new(
                    "cfg-json-paste-clipboard",
                    rust_i18n::t!("config_editor.import_clipboard").into_owned(),
                )
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Small)
                .on_click(cx.listener(|this, _event, _window, cx| {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        this.apply_json_text(&text, cx);
                    }
                })),
            )
            .child(
                Button::new(
                    "cfg-json-open-ext",
                    rust_i18n::t!("config_editor.open_external").into_owned(),
                )
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Small)
                .on_click(cx.listener(|this, _event, _window, _cx| {
                    if let Some(path) = this.path.clone() {
                        open_in_default_editor(path);
                    }
                })),
            )
            .child(
                Button::new(
                    "cfg-json-reload",
                    rust_i18n::t!("config_editor.reload_file").into_owned(),
                )
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Small)
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.reload_from_disk(cx);
                })),
            );

        let direct_row = div()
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
                    .child(self.json_patch_input.clone()),
            )
            .child(
                div().flex_shrink_0().child(
                    Button::new(
                        "cfg-json-apply-input",
                        rust_i18n::t!("config_editor.apply_json").into_owned(),
                    )
                    .variant(ButtonVariant::Primary)
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        let raw = this.json_patch_input.read(cx).text().to_owned();
                        this.apply_json_text(&raw, cx);
                    })),
                ),
            );

        div()
            .flex()
            .flex_col()
            .gap(theme::s_8())
            .child(tools)
            .child(direct_row)
            .child(json_preview)
    }
}

impl Render for ConfigEditorPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.is_open() {
            return div();
        }

        let path_label = self
            .path
            .as_deref()
            .map_or_default(|p| p.display().to_string());

        let mode_track = segmented_track()
            .child(
                SegmentOption::new(
                    "cfg-mode-form",
                    rust_i18n::t!("config_editor.mode_form").into_owned(),
                    self.mode == ConfigEditorMode::Form,
                )
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.mode = ConfigEditorMode::Form;
                    cx.notify();
                })),
            )
            .child(
                SegmentOption::new(
                    "cfg-mode-json",
                    rust_i18n::t!("config_editor.mode_json").into_owned(),
                    self.mode == ConfigEditorMode::Json,
                )
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.sync_config_from_inputs(cx);
                    this.mode = ConfigEditorMode::Json;
                    cx.notify();
                })),
            );

        let header = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(theme::s_8())
            .child(mode_track)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme::s_6())
                    .child(
                        Button::new(
                            "cfg-btn-save",
                            rust_i18n::t!("config_editor.save_action").into_owned(),
                        )
                        .variant(ButtonVariant::Primary)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.save_to_disk(cx);
                            },
                        )),
                    )
                    .child(
                        Button::new(
                            "cfg-btn-close",
                            rust_i18n::t!("config_editor.close_action").into_owned(),
                        )
                        .variant(ButtonVariant::Subtle)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.close(cx);
                            },
                        )),
                    ),
            );

        let mut card = Card::new()
            .heading(rust_i18n::t!("config_editor.title").into_owned())
            .description(path_label)
            .child(header);

        if self.mode == ConfigEditorMode::Form {
            card = card.child(self.render_form(cx));
        } else {
            card = card.child(self.render_json(cx));
        }

        if let Some(notice) = &self.notice {
            card = card.child(theme::type_detail(div()).child(notice.clone()));
        }

        div().child(card)
    }
}

fn field_box(label: String, input: Entity<TextInput>) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .gap(theme::s_4())
        .child(theme::type_detail(div()).child(label))
        .child(input)
}
