//! Background `basalt --gpu-plan` refresh for the Config Studio VRAM card.
//!
//! The studio pushes the current draft's launch-relevant fields into a debounced background
//! probe; the engine's dry-run memory plan is rendered under the heuristic VRAM estimate.
//! Unsupported engines and probe failures fail open: the heuristic estimate stays and the
//! section explains why no engine plan is shown. Nothing here gates saving or launching.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use basalt_engines::basalt_config::EditableBasaltConfig;
use basalt_engines::gpu_plan::{
    GpuPlanOutcome, GpuPlanReport, GpuPlanRequest, GpuPlanVerdict, run_gpu_plan,
};
use basalt_ui::theme;
use gpui::{Context, ParentElement, Styled, div};
use parking_lot::Mutex;

use super::ConfigStudio;

/// Debounce window before changed draft fields trigger a new plan refresh.
const GPU_PLAN_DEBOUNCE: Duration = Duration::from_millis(750);

/// Upper bound for one `--gpu-plan` invocation before showing a fallback.
const GPU_PLAN_TIMEOUT: Duration = Duration::from_secs(20);

/// Stable identity of a gpu-plan request keyed by the draft fields it maps to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct GpuPlanRequestKey {
    /// Engine executable the plan runs against.
    pub(crate) exe: PathBuf,
    /// Model pack the plan sizes.
    pub(crate) model: PathBuf,
    /// Trimmed `models[0].kv` draft value.
    pub(crate) kv: String,
    /// Trimmed max-context draft value as typed.
    pub(crate) max_context: String,
    /// Trimmed gpu draft value.
    pub(crate) gpu: String,
    /// Trimmed gpu-mode draft value.
    pub(crate) gpu_mode: String,
    /// Trimmed expert-cache draft value.
    pub(crate) expert_cache: String,
    /// Trimmed kv-pool draft value after CLI mapping.
    pub(crate) kv_pool: String,
}

/// Maps one studio draft onto a gpu-plan request; `None` when no model is known.
///
/// The model comes from the draft's `models[0].model`, falling back to the shell-selected
/// model. Empty draft fields are omitted from the request but keep their raw text in the
/// key so edits re-trigger the probe. `kv-pool: true` maps to the CLI's `on`.
#[must_use]
pub(crate) fn build_gpu_plan_request(
    exe: &Path,
    draft: &EditableBasaltConfig,
    fallback_model: Option<&Path>,
) -> Option<(GpuPlanRequestKey, GpuPlanRequest)> {
    let model = crate::config_studio::config_model_path(&draft.to_pretty_json())
        .or_else(|| fallback_model.map(Path::to_path_buf))?;
    let trimmed = |value: &str| {
        let text = value.trim();
        (!text.is_empty()).then(|| text.to_owned())
    };
    let kv = trimmed(&draft.kv);
    let max_context = trimmed(&draft.max_context);
    let gpu = trimmed(&draft.gpu);
    let gpu_mode = trimmed(&draft.gpu_mode);
    let expert_cache = trimmed(&draft.expert_cache);
    let kv_pool = trimmed(&draft.kv_pool).map(|value| match value.as_str() {
        "true" => "on".to_owned(),
        other => other.to_owned(),
    });
    let key = GpuPlanRequestKey {
        exe: exe.to_path_buf(),
        model: model.clone(),
        kv: kv.clone().unwrap_or_default(),
        max_context: max_context.clone().unwrap_or_default(),
        gpu: gpu.clone().unwrap_or_default(),
        gpu_mode: gpu_mode.clone().unwrap_or_default(),
        expert_cache: expert_cache.clone().unwrap_or_default(),
        kv_pool: kv_pool.clone().unwrap_or_default(),
    };
    let request = GpuPlanRequest {
        exe: exe.to_path_buf(),
        model: Some(model),
        kv,
        max_context: max_context.and_then(|value| value.parse().ok()),
        gpu,
        gpu_mode,
        gpu_share: None,
        expert_cache,
        kv_pool,
    };
    Some((key, request))
}

/// Decides whether a debounced refresh should issue for `key` right now.
///
/// A request issues only when the observed key differs from the last issued one, the key
/// has been stable for at least `debounce`, and no probe is in flight.
#[must_use]
pub(crate) fn should_refresh(
    key: &GpuPlanRequestKey,
    last_issued: Option<&GpuPlanRequestKey>,
    changed_for: Option<Duration>,
    in_flight: bool,
    debounce: Duration,
) -> bool {
    !in_flight && last_issued != Some(key) && changed_for.is_some_and(|elapsed| elapsed >= debounce)
}

/// Formats a short human elapsed time such as `37s`, `4m`, or `2h`.
#[must_use]
pub(crate) fn format_elapsed(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h", secs / 3600)
    }
}

/// Builds the human-readable parameter summary shown next to a plan result.
#[must_use]
fn build_params_label(key: &GpuPlanRequestKey) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (flag, value) in [
        ("kv", &key.kv),
        ("context", &key.max_context),
        ("gpu", &key.gpu),
        ("gpu-mode", &key.gpu_mode),
        ("expert-cache", &key.expert_cache),
        ("kv-pool", &key.kv_pool),
    ] {
        if !value.is_empty() {
            parts.push(format!("{flag}={value}"));
        }
    }
    if parts.is_empty() {
        rust_i18n::t!("config_studio.gpu_plan_defaults").into_owned()
    } else {
        parts.join(" · ")
    }
}

/// Why the heuristic estimate stays on screen without an engine plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GpuPlanFallbackKind {
    /// The engine predates `--gpu-plan`.
    Unsupported,
    /// The probe failed (timeout, invalid JSON, or spawn error).
    Error,
}

/// What the VRAM card currently shows for the engine-plan section.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum GpuPlanDisplay {
    /// A probe is running for the current key.
    Running,
    /// The engine answered with a memory plan.
    Plan(Box<GpuPlanReport>),
    /// The engine answered but reported no memory plan for this model.
    Unavailable {
        /// Engine-provided reason, when present.
        reason: Option<String>,
    },
    /// No usable engine plan; the heuristic estimate above still applies.
    Fallback {
        /// Why no engine plan is shown.
        kind: GpuPlanFallbackKind,
        /// Engine stderr or error text, preserved verbatim.
        detail: String,
    },
}

/// A completed gpu-plan result waiting to be consumed by the polling loop.
#[derive(Debug)]
pub(crate) struct GpuPlanResult {
    /// Generation counter tagging the request that produced this result.
    generation: u64,
    /// Request key the result belongs to.
    key: GpuPlanRequestKey,
    /// Parameter summary captured when the request was issued.
    params_label: String,
    /// Moment the engine answered.
    captured_at: Instant,
    /// Classified engine answer.
    outcome: Result<GpuPlanOutcome, String>,
}

/// The rendered engine-plan state plus the request key it belongs to.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct GpuPlanShown {
    /// Key of the request this state describes.
    key: GpuPlanRequestKey,
    /// Parameter summary captured when the request was issued.
    params_label: String,
    /// Moment the engine answered, when one has.
    captured_at: Option<Instant>,
    /// What to show.
    display: GpuPlanDisplay,
}

impl GpuPlanShown {
    fn from_result(result: GpuPlanResult) -> Self {
        let display = match result.outcome {
            Ok(GpuPlanOutcome::Plan(report)) => match report.memory {
                Some(_) => GpuPlanDisplay::Plan(report),
                None => GpuPlanDisplay::Unavailable {
                    reason: report.memory_reason.clone(),
                },
            },
            Ok(GpuPlanOutcome::Unsupported(info)) => GpuPlanDisplay::Fallback {
                kind: GpuPlanFallbackKind::Unsupported,
                detail: info.stderr.trim().to_owned(),
            },
            Err(detail) => GpuPlanDisplay::Fallback {
                kind: GpuPlanFallbackKind::Error,
                detail,
            },
        };
        Self {
            key: result.key,
            params_label: result.params_label,
            captured_at: Some(result.captured_at),
            display,
        }
    }
}

/// Background gpu-plan state owned by `ConfigStudio`.
#[derive(Debug)]
pub(crate) struct GpuPlanUi {
    /// Engine executable pushed in by the shell.
    exe: Option<PathBuf>,
    /// Whether a probe is currently running.
    in_flight: bool,
    /// Bumped per issued request; stale results are dropped by generation.
    generation: u64,
    /// Completed results waiting for the next tick.
    pending: Arc<Mutex<Option<GpuPlanResult>>>,
    /// Key of the last issued request.
    last_issued: Option<GpuPlanRequestKey>,
    /// Key observed on the most recent tick.
    observed_key: Option<GpuPlanRequestKey>,
    /// When the observed key last changed.
    key_changed_at: Option<Instant>,
    /// State currently rendered, when it matches the current key.
    shown: Option<GpuPlanShown>,
}

impl Default for GpuPlanUi {
    fn default() -> Self {
        Self {
            exe: None,
            in_flight: false,
            generation: 0,
            pending: Arc::new(Mutex::new(None)),
            last_issued: None,
            observed_key: None,
            key_changed_at: None,
            shown: None,
        }
    }
}

/// Builds the current request from the studio's engine path, draft, and selected model.
fn studio_current_request(studio: &ConfigStudio) -> Option<(GpuPlanRequestKey, GpuPlanRequest)> {
    let exe = studio.gpu_plan.exe.clone()?;
    let file = studio.selected_file()?;
    build_gpu_plan_request(&exe, &file.draft, studio.context.model_path.as_deref())
}

impl ConfigStudio {
    /// Stores the engine executable used for gpu-plan probes; a change invalidates the
    /// last issued key so the next tick re-plans against the new executable.
    pub(crate) fn set_gpu_plan_exe(&mut self, exe: Option<PathBuf>, cx: &mut Context<Self>) {
        if self.gpu_plan.exe != exe {
            self.gpu_plan.exe = exe;
            self.gpu_plan.last_issued = None;
            cx.notify();
        }
    }
}

/// Per-tick gpu-plan work: drain finished results, then issue a debounced refresh.
pub(crate) fn on_studio_tick(studio: &mut ConfigStudio, cx: &mut Context<ConfigStudio>) {
    if let Some(result) = studio.gpu_plan.pending.lock().take()
        && result.generation == studio.gpu_plan.generation
    {
        studio.gpu_plan.in_flight = false;
        studio.gpu_plan.shown = Some(GpuPlanShown::from_result(result));
        cx.notify();
    }

    let Some((key, request)) = studio_current_request(studio) else {
        return;
    };
    let ui = &mut studio.gpu_plan;
    if ui.observed_key.as_ref() != Some(&key) {
        ui.observed_key = Some(key.clone());
        ui.key_changed_at = Some(Instant::now());
    }
    let changed_for = ui.key_changed_at.map(|at| at.elapsed());
    if !should_refresh(
        &key,
        ui.last_issued.as_ref(),
        changed_for,
        ui.in_flight,
        GPU_PLAN_DEBOUNCE,
    ) {
        return;
    }

    let params_label = build_params_label(&key);
    ui.in_flight = true;
    ui.last_issued = Some(key.clone());
    ui.generation += 1;
    ui.shown = Some(GpuPlanShown {
        key: key.clone(),
        params_label: params_label.clone(),
        captured_at: None,
        display: GpuPlanDisplay::Running,
    });
    let pending = Arc::clone(&ui.pending);
    let generation = ui.generation;
    basalt_platform::spawn_thread("basalt-gpu-plan", move || {
        let outcome = run_gpu_plan(&request, GPU_PLAN_TIMEOUT).map_err(|err| err.to_string());
        let result = GpuPlanResult {
            generation,
            key,
            params_label,
            captured_at: Instant::now(),
            outcome,
        };
        *pending.lock() = Some(result);
    });
    cx.notify();
}

/// Appends the engine-plan section under the heuristic VRAM estimate, when it matches
/// the studio's current request key.
#[must_use]
pub(crate) fn append_engine_plan_section(col: gpui::Div, studio: &ConfigStudio) -> gpui::Div {
    let Some(shown) = studio.gpu_plan.shown.as_ref() else {
        return col;
    };
    let Some((key, _)) = studio_current_request(studio) else {
        return col;
    };
    if shown.key != key {
        return col;
    }
    col.child(render_shown(shown))
}

fn render_shown(shown: &GpuPlanShown) -> gpui::Div {
    let mut col = div()
        .flex()
        .flex_col()
        .gap(theme::s_4())
        .pt(theme::s_6())
        .child(
            theme::type_card_heading(div())
                .child(rust_i18n::t!("config_studio.gpu_plan_title").into_owned()),
        )
        .child(
            theme::type_mono(div())
                .text_size(theme::fs_11())
                .text_color(theme::text_muted())
                .child(
                    rust_i18n::t!("config_studio.gpu_plan_params")
                        .replace("{params}", &shown.params_label),
                ),
        );

    if let Some(captured_at) = shown.captured_at {
        col = col.child(
            theme::type_caption(div())
                .text_color(theme::text_muted())
                .child(
                    rust_i18n::t!("config_studio.gpu_plan_snapshot")
                        .replace("{elapsed}", &format_elapsed(captured_at.elapsed())),
                ),
        );
    }

    match &shown.display {
        GpuPlanDisplay::Running => {
            col = col.child(
                theme::type_detail(div())
                    .text_color(theme::text_muted())
                    .child(rust_i18n::t!("config_studio.gpu_plan_running").into_owned()),
            );
        }
        GpuPlanDisplay::Fallback { kind, detail } => {
            let text = match kind {
                GpuPlanFallbackKind::Unsupported => {
                    rust_i18n::t!("config_studio.gpu_plan_fallback_unsupported").into_owned()
                }
                GpuPlanFallbackKind::Error => {
                    rust_i18n::t!("config_studio.gpu_plan_fallback_error")
                        .replace("{detail}", detail)
                }
            };
            col = col.child(
                theme::type_detail(div())
                    .text_color(theme::text_muted())
                    .child(text),
            );
            if matches!(kind, GpuPlanFallbackKind::Error) && !detail.trim().is_empty() {
                col = col.child(
                    theme::type_mono(div())
                        .text_size(theme::fs_11())
                        .text_color(theme::danger())
                        .child(detail.clone()),
                );
            }
        }
        GpuPlanDisplay::Unavailable { reason } => {
            let text = match reason {
                Some(reason) => rust_i18n::t!("config_studio.gpu_plan_memory_unavailable")
                    .replace("{reason}", reason),
                None => {
                    rust_i18n::t!("config_studio.gpu_plan_memory_unavailable_generic").into_owned()
                }
            };
            col = col.child(
                theme::type_detail(div())
                    .text_color(theme::text_muted())
                    .child(text),
            );
        }
        GpuPlanDisplay::Plan(report) => col = render_plan(report, col),
    }
    col
}

#[expect(
    clippy::too_many_lines,
    reason = "single layout builder for every plan detail block"
)]
fn render_plan(report: &GpuPlanReport, col: gpui::Div) -> gpui::Div {
    let mut col = col;
    if !report.warning.is_empty() {
        col = col.child(
            theme::type_caption(div())
                .text_color(theme::signal())
                .child(
                    rust_i18n::t!("config_studio.gpu_plan_warning")
                        .replace("{text}", &report.warning),
                ),
        );
    }
    if !report.error.is_empty() {
        col = col.child(
            theme::type_caption(div())
                .text_color(theme::danger())
                .child(
                    rust_i18n::t!("config_studio.gpu_plan_error_field")
                        .replace("{text}", &report.error),
                ),
        );
    }
    let Some(memory) = report.memory.as_ref() else {
        return col;
    };

    let (verdict, color) = match memory.verdict {
        GpuPlanVerdict::Fits => (
            rust_i18n::t!("config_studio.gpu_plan_verdict_fits").into_owned(),
            theme::synced(),
        ),
        GpuPlanVerdict::Ram => (
            rust_i18n::t!("config_studio.gpu_plan_verdict_ram").into_owned(),
            theme::signal(),
        ),
        GpuPlanVerdict::No => (
            rust_i18n::t!("config_studio.gpu_plan_verdict_no").into_owned(),
            theme::danger(),
        ),
    };
    col = col.child(theme::type_detail(div()).text_color(color).child(verdict));

    if !memory.why.is_empty() {
        col = col.child(
            theme::type_mono(div())
                .text_size(theme::fs_11())
                .text_color(theme::danger())
                .child(rust_i18n::t!("config_studio.gpu_plan_why").replace("{why}", &memory.why)),
        );
    }

    if memory.experts.total > 0 {
        col = col.child(
            theme::type_caption(div())
                .text_color(theme::text_muted())
                .child(
                    rust_i18n::t!("config_studio.gpu_plan_experts_total")
                        .replace("{count}", &memory.experts.total.to_string())
                        .replace("{gib}", &gib(memory.experts.bytes)),
                ),
        );
    }

    for card in &memory.cards {
        let buffers = card.workspace + card.runtime + card.vision;
        col = col
            .child(
                theme::type_detail(div()).child(
                    rust_i18n::t!("config_studio.gpu_plan_card")
                        .replace("{device}", &card.device.to_string())
                        .replace("{role}", &card.role)
                        .replace("{used}", &gib(card.used))
                        .replace("{total}", &gib(card.total))
                        .replace("{free}", &gib(card.free)),
                ),
            )
            .child(
                theme::type_mono(div())
                    .text_size(theme::fs_11())
                    .text_color(theme::text_muted())
                    .child(
                        rust_i18n::t!("config_studio.gpu_plan_card_detail")
                            .replace("{weights}", &gib(card.weights))
                            .replace("{kv}", &gib(card.kv.bytes))
                            .replace("{experts}", &gib(card.experts.bytes))
                            .replace("{buffers}", &gib(buffers)),
                    ),
            );
    }

    if memory.host.experts > 0 || memory.host.expert_bytes > 0 || memory.host.pinned > 0 {
        col = col.child(
            theme::type_caption(div())
                .text_color(theme::text_muted())
                .child(
                    rust_i18n::t!("config_studio.gpu_plan_host")
                        .replace("{count}", &memory.host.experts.to_string())
                        .replace("{gib}", &gib(memory.host.expert_bytes))
                        .replace("{pinned}", &gib(memory.host.pinned))
                        .replace("{available}", &gib(memory.host.available)),
                ),
        );
    }

    for (kv, largest) in &memory.largest_context {
        col = col.child(
            theme::type_mono(div())
                .text_size(theme::fs_11())
                .text_color(theme::text_muted())
                .child(
                    rust_i18n::t!("config_studio.gpu_plan_largest_context")
                        .replace("{kv}", kv)
                        .replace("{starts}", &largest.starts.to_string())
                        .replace("{fits}", &largest.fits.to_string()),
                ),
        );
    }
    col
}

/// Formats a byte count as GiB with one decimal place.
fn gib(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use basalt_engines::gpu_plan::GpuPlanMemory;

    const EXE: &str = "C:/basalt/basalt.exe";

    fn sample_report(memory: Option<&str>) -> GpuPlanReport {
        let json = match memory {
            Some(memory) => format!(r#"{{"memory": {memory}}}"#),
            None => r#"{"memory": null, "memory_reason": "not covered"}"#.to_owned(),
        };
        serde_json::from_str(&json).expect("report fixture")
    }

    fn fits_memory() -> GpuPlanMemory {
        serde_json::from_str(r#"{"kv": "int8", "context": 32768, "verdict": "fits", "why": ""}"#)
            .expect("memory fixture")
    }

    fn result_for(outcome: Result<GpuPlanOutcome, String>) -> GpuPlanResult {
        GpuPlanResult {
            generation: 1,
            key: GpuPlanRequestKey::default(),
            params_label: "kv=int8".to_owned(),
            captured_at: Instant::now(),
            outcome,
        }
    }

    #[test]
    fn request_uses_draft_model_and_maps_kv_pool_true_to_on() {
        let mut draft = EditableBasaltConfig::default_for_model(Some(Path::new("D:/m/p.basalt")));
        draft.kv = " nvfp4 ".to_owned();
        draft.max_context = "32768".to_owned();
        draft.gpu = "0".to_owned();
        draft.gpu_mode = "peer".to_owned();
        draft.expert_cache = "auto".to_owned();
        draft.kv_pool = "true".to_owned();

        let (key, request) =
            build_gpu_plan_request(Path::new(EXE), &draft, None).expect("request with draft model");
        assert_eq!(request.model.as_deref(), Some(Path::new("D:/m/p.basalt")));
        assert_eq!(request.kv.as_deref(), Some("nvfp4"));
        assert_eq!(request.max_context, Some(32768));
        assert_eq!(request.gpu.as_deref(), Some("0"));
        assert_eq!(request.gpu_mode.as_deref(), Some("peer"));
        assert_eq!(request.expert_cache.as_deref(), Some("auto"));
        assert_eq!(request.kv_pool.as_deref(), Some("on"));
        assert_eq!(key.kv_pool, "on");
        assert_eq!(key.exe, PathBuf::from(EXE));
    }

    #[test]
    fn request_falls_back_to_shell_model_and_keeps_blank_fields_out() {
        let mut draft = EditableBasaltConfig::default_for_model(None);
        draft.kv = "   ".to_owned();
        draft.max_context = String::new();
        draft.gpu = String::new();
        draft.gpu_mode = String::new();
        let (key, request) = build_gpu_plan_request(
            Path::new(EXE),
            &draft,
            Some(Path::new("D:/m/fallback.basalt")),
        )
        .expect("request with fallback model");
        assert_eq!(
            request.model.as_deref(),
            Some(Path::new("D:/m/fallback.basalt"))
        );
        assert_eq!(key.model, PathBuf::from("D:/m/fallback.basalt"));
        assert_eq!(request.kv, None);
        assert_eq!(request.max_context, None);
        assert_eq!(request.gpu, None);
        assert_eq!(request.gpu_mode, None);
        assert_eq!(request.kv_pool, None);
        assert!(key.kv.is_empty());
        assert!(key.kv_pool.is_empty());
        // The starter config's default expert-cache "auto" is carried through.
        assert_eq!(request.expert_cache.as_deref(), Some("auto"));
    }

    #[test]
    fn unparseable_max_context_stays_in_key_but_leaves_request() {
        let mut draft = EditableBasaltConfig::default_for_model(Some(Path::new("D:/m/p.basalt")));
        draft.max_context = "32k-ish".to_owned();
        let (key, request) = build_gpu_plan_request(Path::new(EXE), &draft, None).expect("request");
        assert_eq!(request.max_context, None);
        assert_eq!(key.max_context, "32k-ish");
    }

    #[test]
    fn missing_model_everywhere_yields_no_request() {
        let draft = EditableBasaltConfig::default_for_model(None);
        assert!(build_gpu_plan_request(Path::new(EXE), &draft, None).is_none());
    }

    #[test]
    fn refresh_decision_respects_debounce_and_single_flight() {
        let debounce = GPU_PLAN_DEBOUNCE;
        let issued = GpuPlanRequestKey {
            kv: "int8".to_owned(),
            ..GpuPlanRequestKey::default()
        };
        let changed = GpuPlanRequestKey {
            kv: "fp16".to_owned(),
            ..GpuPlanRequestKey::default()
        };

        // Same key as the last issued request: nothing to do.
        assert!(!should_refresh(
            &issued,
            Some(&issued),
            Some(Duration::from_secs(5)),
            false,
            debounce,
        ));
        // Key changed but not yet stable: keep waiting.
        assert!(!should_refresh(
            &changed,
            Some(&issued),
            Some(Duration::from_millis(100)),
            false,
            debounce,
        ));
        // Stability not yet observed.
        assert!(!should_refresh(
            &changed,
            Some(&issued),
            None,
            false,
            debounce
        ));
        // Probe already running.
        assert!(!should_refresh(
            &changed,
            Some(&issued),
            Some(Duration::from_secs(5)),
            true,
            debounce,
        ));
        // Stable past the debounce window: issue.
        assert!(should_refresh(
            &changed,
            Some(&issued),
            Some(Duration::from_millis(800)),
            false,
            debounce,
        ));
    }

    #[test]
    fn elapsed_formatting_is_compact() {
        assert_eq!(format_elapsed(Duration::from_secs(37)), "37s");
        assert_eq!(format_elapsed(Duration::from_secs(125)), "2m");
        assert_eq!(format_elapsed(Duration::from_secs(7300)), "2h");
    }

    #[test]
    fn params_label_lists_nonempty_fields_only() {
        let key = GpuPlanRequestKey {
            kv: "nvfp4".to_owned(),
            max_context: "32768".to_owned(),
            ..GpuPlanRequestKey::default()
        };
        assert_eq!(build_params_label(&key), "kv=nvfp4 · context=32768");

        let empty = GpuPlanRequestKey::default();
        assert_eq!(
            build_params_label(&empty),
            rust_i18n::t!("config_studio.gpu_plan_defaults").into_owned()
        );
    }

    #[test]
    fn shown_state_maps_every_outcome() {
        let shown = GpuPlanShown::from_result(result_for(Ok(GpuPlanOutcome::Plan(Box::new(
            sample_report(Some(
                r#"{"kv": "int8", "context": 32768, "verdict": "fits", "why": ""}"#,
            )),
        )))));
        assert!(matches!(shown.display, GpuPlanDisplay::Plan(_)));

        let unavailable = GpuPlanShown::from_result(result_for(Ok(GpuPlanOutcome::Plan(
            Box::new(sample_report(None)),
        ))));
        assert!(matches!(
            unavailable.display,
            GpuPlanDisplay::Unavailable { .. }
        ));

        let unsupported = GpuPlanShown::from_result(result_for(Ok(GpuPlanOutcome::Unsupported(
            basalt_engines::gpu_plan::UnsupportedGpuPlan {
                exit_code: Some(2),
                stdout: String::new(),
                stderr: "unknown argument".to_owned(),
            },
        ))));
        assert_eq!(
            unsupported.display,
            GpuPlanDisplay::Fallback {
                kind: GpuPlanFallbackKind::Unsupported,
                detail: "unknown argument".to_owned(),
            }
        );

        let errored = GpuPlanShown::from_result(result_for(Err("timed out".to_owned())));
        assert_eq!(
            errored.display,
            GpuPlanDisplay::Fallback {
                kind: GpuPlanFallbackKind::Error,
                detail: "timed out".to_owned(),
            }
        );
    }

    #[test]
    fn gib_formatting_matches_the_heuristic_card() {
        assert_eq!(gib(1024 * 1024 * 1024), "1.0");
        assert_eq!(gib(1_610_612_736), "1.5");
        assert_eq!(gib(0), "0.0");
    }

    #[test]
    fn fits_memory_fixture_has_expected_shape() {
        let memory = fits_memory();
        assert_eq!(memory.verdict, GpuPlanVerdict::Fits);
        assert_eq!(memory.context, 32768);
    }
}
