//! Model-scoped Config Studio: per-model Basalt JSON config files with live validation,
//! diffs, external-change detection, preset binding, and VRAM fit estimation.
//!
//! The studio only ever shows config files whose `models[0].model` matches the current
//! model (case-insensitive `path_key` comparison), plus in-memory drafts that have not
//! been saved yet. All read-only shell context (selected model, presets, effective
//! config path, GPU inventory) is pushed in by the shell; this entity never reaches
//! back into the shell directly except through two shared event channels:
//!
//! - `alias_events`: shared with the Workbench config editor; saving here pushes a
//!   `ConfigAliasChange` that the shell tick loop forwards to the API runtime.
//! - `preset_binding_requests`: studio-only channel; the shell tick loop applies
//!   `set_preset_config_path` + `persist_presets` when a request is queued.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use basalt_engines::basalt_config::EditableBasaltConfig;
use basalt_platform::dialog::open_in_default_editor;
use basalt_ui::components::{
    Button, ButtonSize, ButtonVariant, Card, SegmentOption, segmented_track,
};
use basalt_ui::text_input::TextInput;
use basalt_ui::theme;
use gpui::prelude::FluentBuilder;
use gpui::{
    AppContext, ClipboardItem, Context, Entity, Focusable, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, ParentElement, Render, StatefulInteractiveElement, Styled, Window,
    deferred, div, px,
};
use parking_lot::Mutex;

use crate::api_models::{ConfigAliasChange, MAX_ALIAS_LEN, path_key};
use crate::config_editor::GpuChoice;

/// Interval between throttled config-directory rescans and external-change checks.
const REFRESH_INTERVAL: Duration = Duration::from_secs(2);

/// Config field keys edited by the studio form, in display order.
const FIELD_KEYS: [&str; 20] = [
    "alias",
    "gpu",
    "gpu-mode",
    "kv",
    "drafter",
    "vision",
    "max-context",
    "prefill",
    "expert-cache",
    "resident-budget-gib",
    "mmap-experts",
    "resident-experts",
    "fit-max-tokens",
    "reasoning-effort",
    "reasoning-budget-tokens",
    "temperature",
    "top-p",
    "top-k",
    "min-p",
    "repetition-penalty",
];

/// Valid values for enum-shaped config fields (empty string means "auto/unset").
const ENUM_OPTIONS: [(&str, &[&str]); 5] = [
    ("gpu-mode", &["peer", "split", "tensor", "pool"]),
    ("kv", &["fp16", "int8", "fp8", "nvfp4", "k8v4", "k8v5"]),
    ("drafter", &["mtp", "dflash2", "dmtp"]),
    ("vision", &["dynamic", "cpu"]),
    (
        "reasoning-effort",
        &["none", "low", "medium", "high", "xhigh", "max"],
    ),
];

/// Recommended upper bound for `max-context` beyond which a warning is raised.
const MAX_CONTEXT_WARN: u64 = 32_768;

/// One validation finding attached to a form field key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StudioIssue {
    /// Field key from `FIELD_KEYS`.
    pub field: &'static str,
    /// i18n key describing the problem (rendered through `rust_i18n::t!`).
    pub message_key: &'static str,
}

/// Validation result for one draft config: blocking errors plus soft warnings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct StudioValidation {
    /// Errors that block saving.
    pub errors: Vec<StudioIssue>,
    /// Warnings that never block saving.
    pub warnings: Vec<StudioIssue>,
}

impl StudioValidation {
    /// Returns the error message key for a field, if the field has one.
    #[must_use]
    pub(crate) fn error_for(&self, field: &str) -> Option<&'static str> {
        self.errors
            .iter()
            .find(|issue| issue.field == field)
            .map(|issue| issue.message_key)
    }

    /// Whether the draft is free of blocking errors.
    #[must_use]
    pub(crate) fn is_clean(&self) -> bool {
        self.errors.is_empty()
    }
}

/// Parses a float the way JavaScript `Number()` does for validation purposes:
/// optional surrounding whitespace, optional sign, decimal point and exponent allowed,
/// no hex, no `inf`/`nan` words.
fn parse_loose_float(raw: impl AsRef<str>) -> Option<f64> {
    let trimmed = raw.as_ref().trim();
    if trimmed.is_empty() {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        i = 1;
    }
    let mut seen_digit = false;
    let mut seen_dot = false;
    while i < bytes.len() {
        match bytes[i] {
            b'0'..=b'9' => seen_digit = true,
            b'.' if !seen_dot => seen_dot = true,
            b'e' | b'E' => {
                // Exponent may carry a sign and must be followed by at least one digit.
                i += 1;
                if matches!(bytes.get(i), Some(b'+' | b'-')) {
                    i += 1;
                }
                let mut exp_digits = false;
                while matches!(bytes.get(i), Some(b'0'..=b'9')) {
                    exp_digits = true;
                    i += 1;
                }
                if !exp_digits {
                    return None;
                }
                return trimmed.parse::<f64>().ok();
            }
            _ => return None,
        }
        i += 1;
    }
    if !seen_digit {
        return None;
    }
    trimmed.parse::<f64>().ok()
}

/// Parses an unsigned integer written as plain decimal digits.
fn parse_plain_uint(raw: impl AsRef<str>) -> Option<u64> {
    let trimmed = raw.as_ref().trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    trimmed.parse::<u64>().ok()
}

/// Validates one draft config. Mirrors the prototype semantics: alias and the four
/// sampling defaults are required; every other field is optional but validated when set.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "one flat validation chain over every config field"
)]
pub(crate) fn validate_studio_config(cfg: &EditableBasaltConfig) -> StudioValidation {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    // Alias: required, bounded length, no control chars / quotes / backslashes.
    let alias = cfg.alias.trim();
    if alias.is_empty() {
        errors.push(StudioIssue {
            field: "alias",
            message_key: "config_studio.err_alias_empty",
        });
    } else if alias
        .chars()
        .any(|c| c.is_control() || matches!(c, '"' | '\\'))
    {
        errors.push(StudioIssue {
            field: "alias",
            message_key: "config_studio.err_alias_chars",
        });
    } else if alias.chars().count() > MAX_ALIAS_LEN {
        errors.push(StudioIssue {
            field: "alias",
            message_key: "config_studio.err_alias_long",
        });
    }

    // Optional positive integers.
    for field in ["max-context", "prefill"] {
        let raw = field_value(cfg, field);
        if !raw.trim().is_empty() && parse_plain_uint(raw).is_none_or(|v| v == 0) {
            errors.push(StudioIssue {
                field,
                message_key: "config_studio.err_positive_int",
            });
        }
    }

    // Enum-shaped fields: validated only when non-empty.
    for (field, allowed) in ENUM_OPTIONS {
        let raw = field_value(cfg, field).to_ascii_lowercase();
        if !raw.is_empty() && !allowed.contains(&raw.as_str()) {
            errors.push(StudioIssue {
                field,
                message_key: "config_studio.err_enum",
            });
        }
    }

    // temperature: required, [0, 2].
    let temperature = field_value(cfg, "temperature");
    match parse_loose_float(temperature) {
        Some(v) if (0.0..=2.0).contains(&v) => {}
        _ => errors.push(StudioIssue {
            field: "temperature",
            message_key: "config_studio.err_temperature",
        }),
    }

    // top-p: required, (0, 1].
    let top_p = field_value(cfg, "top-p");
    match parse_loose_float(top_p) {
        Some(v) if v > 0.0 && v <= 1.0 => {}
        _ => errors.push(StudioIssue {
            field: "top-p",
            message_key: "config_studio.err_top_p",
        }),
    }

    // top-k: optional positive integer.
    let top_k = field_value(cfg, "top-k");
    if !top_k.trim().is_empty() && parse_plain_uint(top_k).is_none_or(|v| v == 0) {
        errors.push(StudioIssue {
            field: "top-k",
            message_key: "config_studio.err_positive_int",
        });
    }

    // min-p: required, [0, 1].
    let min_p = field_value(cfg, "min-p");
    match parse_loose_float(min_p) {
        Some(v) if (0.0..=1.0).contains(&v) => {}
        _ => errors.push(StudioIssue {
            field: "min-p",
            message_key: "config_studio.err_min_p",
        }),
    }

    // repetition-penalty: required, (0, 2].
    let rep = field_value(cfg, "repetition-penalty");
    match parse_loose_float(rep) {
        Some(v) if v > 0.0 && v <= 2.0 => {}
        _ => errors.push(StudioIssue {
            field: "repetition-penalty",
            message_key: "config_studio.err_rep_penalty",
        }),
    }

    // reasoning-budget-tokens: optional non-negative integer.
    let budget = field_value(cfg, "reasoning-budget-tokens");
    if !budget.trim().is_empty() && parse_plain_uint(budget).is_none() {
        errors.push(StudioIssue {
            field: "reasoning-budget-tokens",
            message_key: "config_studio.err_non_negative_int",
        });
    }

    // resident-budget-gib: optional "auto" or non-negative number.
    let resident = field_value(cfg, "resident-budget-gib");
    if !resident.trim().is_empty()
        && !resident.trim().eq_ignore_ascii_case("auto")
        && parse_loose_float(resident).is_none_or(|v| v < 0.0)
    {
        errors.push(StudioIssue {
            field: "resident-budget-gib",
            message_key: "config_studio.err_resident_budget",
        });
    }

    // Warnings (never blocking).
    if parse_plain_uint(field_value(cfg, "max-context")).is_some_and(|v| v > MAX_CONTEXT_WARN) {
        warnings.push(StudioIssue {
            field: "max-context",
            message_key: "config_studio.warn_max_context",
        });
    }
    if field_value(cfg, "kv").eq_ignore_ascii_case("fp16") {
        warnings.push(StudioIssue {
            field: "kv",
            message_key: "config_studio.warn_kv_fp16",
        });
    }
    if cfg.mmap_experts != Some(true) {
        warnings.push(StudioIssue {
            field: "mmap-experts",
            message_key: "config_studio.warn_mmap_off",
        });
    }

    StudioValidation { errors, warnings }
}

/// Reads a string field by its `FIELD_KEYS` key.
fn field_value(cfg: &EditableBasaltConfig, key: &str) -> String {
    match key {
        "alias" => cfg.alias.clone(),
        "gpu" => cfg.gpu.clone(),
        "gpu-mode" => cfg.gpu_mode.clone(),
        "kv" => cfg.kv.clone(),
        "drafter" => cfg.drafter.clone(),
        "vision" => cfg.vision.clone(),
        "max-context" => cfg.max_context.clone(),
        "prefill" => cfg.prefill.clone(),
        "expert-cache" => cfg.expert_cache.clone(),
        "resident-budget-gib" => cfg.resident_budget_gib.clone(),
        "mmap-experts" => match cfg.mmap_experts {
            None => String::new(),
            Some(v) => v.to_string(),
        },
        "resident-experts" => match cfg.resident_experts {
            None => String::new(),
            Some(v) => v.to_string(),
        },
        "fit-max-tokens" => match cfg.fit_max_tokens {
            None => String::new(),
            Some(v) => v.to_string(),
        },
        "reasoning-effort" => cfg.reasoning_effort.clone(),
        "reasoning-budget-tokens" => cfg.reasoning_budget_tokens.clone(),
        "temperature" => cfg.temperature.clone(),
        "top-p" => cfg.top_p.clone(),
        "top-k" => cfg.top_k.clone(),
        "min-p" => cfg.min_p.clone(),
        "repetition-penalty" => cfg.repetition_penalty.clone(),
        _ => String::new(),
    }
}

/// Writes `value` into the field addressed by `key`, trimming surrounding whitespace.
fn set_field_value(cfg: &mut EditableBasaltConfig, key: &str, value: &str) {
    let trimmed = value.trim();
    match key {
        "alias" => trimmed.clone_into(&mut cfg.alias),
        "gpu" => trimmed.clone_into(&mut cfg.gpu),
        "gpu-mode" => trimmed.clone_into(&mut cfg.gpu_mode),
        "kv" => trimmed.clone_into(&mut cfg.kv),
        "drafter" => trimmed.clone_into(&mut cfg.drafter),
        "vision" => trimmed.clone_into(&mut cfg.vision),
        "max-context" => trimmed.clone_into(&mut cfg.max_context),
        "prefill" => trimmed.clone_into(&mut cfg.prefill),
        "expert-cache" => trimmed.clone_into(&mut cfg.expert_cache),
        "resident-budget-gib" => trimmed.clone_into(&mut cfg.resident_budget_gib),
        "mmap-experts" => cfg.mmap_experts = parse_optional_bool(trimmed),
        "resident-experts" => cfg.resident_experts = parse_optional_bool(trimmed),
        "fit-max-tokens" => cfg.fit_max_tokens = parse_optional_bool(trimmed),
        "reasoning-effort" => trimmed.clone_into(&mut cfg.reasoning_effort),
        "reasoning-budget-tokens" => trimmed.clone_into(&mut cfg.reasoning_budget_tokens),
        "temperature" => trimmed.clone_into(&mut cfg.temperature),
        "top-p" => trimmed.clone_into(&mut cfg.top_p),
        "top-k" => trimmed.clone_into(&mut cfg.top_k),
        "min-p" => trimmed.clone_into(&mut cfg.min_p),
        "repetition-penalty" => trimmed.clone_into(&mut cfg.repetition_penalty),
        _ => {}
    }
}

fn parse_optional_bool(raw: &str) -> Option<bool> {
    match raw.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// Returns the field keys whose value differs between baseline and draft, in
/// `FIELD_KEYS` display order.
#[must_use]
pub(crate) fn changed_field_keys(
    baseline: &EditableBasaltConfig,
    draft: &EditableBasaltConfig,
) -> Vec<String> {
    FIELD_KEYS
        .iter()
        .copied()
        .filter(|key| field_value(baseline, key) != field_value(draft, key))
        .map(str::to_owned)
        .collect()
}

/// One old/new row in the diff modal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiffRow {
    /// Field key from `FIELD_KEYS`.
    pub field: String,
    /// Value in the "from" side (empty string renders as the empty-value label).
    pub old: String,
    /// Value in the "to" side.
    pub new: String,
}

/// Builds the per-field diff rows between two configs, in display order.
#[must_use]
pub(crate) fn diff_rows(old: &EditableBasaltConfig, new: &EditableBasaltConfig) -> Vec<DiffRow> {
    changed_field_keys(old, new)
        .into_iter()
        .map(|field| DiffRow {
            old: field_value(old, &field),
            new: field_value(new, &field),
            field,
        })
        .collect()
}

/// Extracts `models[0].model` from a raw config JSON string.
#[must_use]
pub(crate) fn config_model_path(raw: &str) -> Option<PathBuf> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let model = value
        .get("models")?
        .as_array()?
        .first()?
        .get("model")?
        .as_str()?;
    let trimmed = model.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    }
}

/// Keeps only config paths whose `models[0].model` matches `model_path`
/// (case-insensitive normalized comparison), given pre-parsed ownership.
#[must_use]
pub(crate) fn filter_owned_configs(
    model_path: &Path,
    entries: impl IntoIterator<Item = (PathBuf, Option<PathBuf>)>,
) -> Vec<PathBuf> {
    let target = path_key(model_path);
    entries
        .into_iter()
        .filter(|(_, owned)| owned.as_deref().is_some_and(|m| path_key(m) == target))
        .map(|(path, _)| path)
        .collect()
}

/// Sanitizes a user-entered name the same way the Workbench preset config path
/// builder does: keep `[A-Za-z0-9_-]`, replace everything else with `_`.
#[must_use]
pub(crate) fn sanitize_name(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Builds the studio config file name for `name` under the current model:
/// `<parent-dir-tag>__<sanitized-name>.config.json`, deduplicated against
/// `taken` with a `-2`, `-3`, ... suffix.
#[must_use]
pub(crate) fn build_config_file_name(
    model_path: Option<&Path>,
    name: &str,
    taken: &BTreeSet<String>,
) -> String {
    let parent_tag = model_path
        .and_then(Path::parent)
        .and_then(|p| p.file_name())
        .and_then(std::ffi::OsStr::to_str)
        .map(sanitize_name)
        .filter(|s| !s.is_empty());
    let stem = sanitize_name(name);
    let stem = if stem.is_empty() {
        "basalt".to_owned()
    } else {
        stem
    };
    let base_stem = match parent_tag {
        Some(dir) => format!("{dir}__{stem}"),
        None => stem,
    };
    let mut candidate = format!("{base_stem}.config.json");
    let mut counter = 2u32;
    while taken.contains(&candidate) {
        candidate = format!("{base_stem}-{counter}.config.json");
        counter += 1;
    }
    candidate
}

/// Derives a friendly title from a config file name: strips the directory, the
/// `.config.json` suffix, the `<parent-tag>__` prefix, and collapses underscore
/// runs into single spaces.
#[must_use]
pub(crate) fn friendly_title(file_name: &str) -> String {
    let stem = file_name
        .rsplit_once(".config.json")
        .map_or(file_name, |(head, _)| head);
    let stem = match stem.rsplit_once("__") {
        Some((_, tail)) if !tail.is_empty() => tail,
        _ => stem,
    };
    let mut title = String::new();
    let mut prev_underscore = false;
    for c in stem.chars() {
        if c == '_' {
            if !prev_underscore && !title.is_empty() {
                title.push(' ');
            }
            prev_underscore = true;
        } else {
            title.push(c);
            prev_underscore = false;
        }
    }
    let title = title.trim().to_owned();
    if title.is_empty() {
        stem.to_owned()
    } else {
        title
    }
}

/// Compares the on-disk text of a config file against the loaded baseline and the
/// user-acknowledged text. Returns `true` when the disk changed since the baseline
/// and the change has not been acknowledged with "keep my edits".
#[must_use]
pub(crate) fn external_change_visible(
    disk_raw: &str,
    baseline_raw: &str,
    ack_raw: Option<&str>,
) -> bool {
    disk_raw != baseline_raw && ack_raw != Some(disk_raw)
}

/// Layout decision for the studio page derived from the window width.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct StudioLayout {
    /// Left file-list column width in pixels.
    pub list_width: f32,
    /// Whether the file list stacks above the editor instead of sitting beside it.
    pub stacked: bool,
    /// Whether the form and the live JSON preview stack vertically instead of
    /// sharing one row inside the editor card.
    pub editor_stacked: bool,
    /// Bottom card arrangement.
    pub bottom: BottomLayout,
}

/// Bottom card arrangement inside the studio page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BottomLayout {
    /// Wide: chain, validation, and file actions share one row.
    ThreeAcross,
    /// Medium: the chain card takes a full row, the other two share a row.
    ChainFullRow,
    /// Narrow: every card takes a full row.
    SingleColumn,
}

/// Maps a viewport width in pixels to the studio layout.
#[must_use]
pub(crate) fn studio_layout(width_px: f32) -> StudioLayout {
    if width_px <= 900.0 {
        StudioLayout {
            list_width: 220.0,
            stacked: true,
            editor_stacked: true,
            bottom: BottomLayout::SingleColumn,
        }
    } else if width_px <= 1120.0 {
        StudioLayout {
            list_width: 248.0,
            stacked: false,
            editor_stacked: false,
            bottom: BottomLayout::ChainFullRow,
        }
    } else {
        StudioLayout {
            list_width: 248.0,
            stacked: false,
            editor_stacked: false,
            bottom: BottomLayout::ThreeAcross,
        }
    }
}

/// One entry in the left file list, fully computed for display.
#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "display flags computed once per rescan and read together"
)]
pub(crate) struct ConfigFileEntry {
    /// Absolute config file path.
    pub path: PathBuf,
    /// File name used for display and search.
    pub file_name: String,
    /// Friendly title derived from the file name.
    pub title: String,
    /// Whether this file is an unsaved in-memory draft.
    pub is_new: bool,
    /// Whether the draft differs from its baseline.
    pub dirty: bool,
    /// Whether the file on disk changed since it was loaded or saved.
    pub external_changed: bool,
    /// Whether the draft has blocking validation errors.
    pub has_errors: bool,
    /// Whether this path is the effective config used at launch.
    pub is_effective: bool,
    /// Whether this path is bound to the model's default preset.
    pub is_default_preset: bool,
}

/// Search filter: keeps files whose friendly title or file name contains the
/// query (case-insensitive); an empty query keeps everything.
#[must_use]
pub(crate) fn filter_files_by_query<'a>(
    files: impl IntoIterator<Item = &'a ConfigFileEntry>,
    query: &str,
) -> Vec<&'a ConfigFileEntry> {
    let q = query.trim().to_lowercase();
    files
        .into_iter()
        .filter(|file| {
            q.is_empty()
                || file.title.to_lowercase().contains(&q)
                || file.file_name.to_lowercase().contains(&q)
        })
        .collect()
}

/// Read-only slice of shell state the studio needs, pushed in by the shell.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct StudioContext {
    /// Whether the Config page is currently visible (gates polling work).
    pub page_active: bool,
    /// Currently selected model file, if any.
    pub model_path: Option<PathBuf>,
    /// Display name of the selected model.
    pub model_name: String,
    /// Model file size in bytes (for the VRAM estimate).
    pub model_size_bytes: u64,
    /// Preset summary for the selected model.
    pub presets: PresetSummary,
    /// Config file the engine would actually launch with.
    pub effective_config_path: Option<PathBuf>,
    /// `profile/configs` directory scanned for model-owned files.
    pub configs_dir: Option<PathBuf>,
    /// Free VRAM in MiB of the first detected GPU (0 when none).
    pub free_vram_mib: u64,
    /// Available system RAM in MiB (for the fit estimate).
    pub available_ram_mib: u64,
}

/// Preset facts needed by the chain card.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PresetSummary {
    /// Total preset count for the model.
    pub count: usize,
    /// Preset names for display.
    pub names: Vec<String>,
    /// Name of the model's default preset.
    pub default_name: Option<String>,
    /// Config file bound to the default preset.
    pub default_config_path: Option<PathBuf>,
}

/// Queued request to bind a config file to the model's default preset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PresetBindingRequest {
    /// Model whose default preset should be re-bound.
    pub model_path: PathBuf,
    /// Preset name to update.
    pub preset_name: String,
    /// Config file path to bind.
    pub config_path: PathBuf,
}

/// Per-file editor state held by `ConfigStudio`.
#[derive(Clone, Debug)]
pub(crate) struct StudioFile {
    /// Whether the file has never been saved to disk.
    pub is_new: bool,
    /// Working copy shown in the form.
    pub draft: EditableBasaltConfig,
    /// Last loaded or saved content.
    pub baseline: EditableBasaltConfig,
    /// Raw text of the baseline (external-change detection).
    pub baseline_raw: String,
    /// Disk text acknowledged via "keep my edits".
    pub external_ack: Option<String>,
    /// Whether the disk currently differs from the baseline.
    pub external_changed: bool,
    /// Cached validation of the draft.
    pub validation: StudioValidation,
}

impl StudioFile {
    fn new_draft(draft: EditableBasaltConfig) -> Self {
        let baseline_raw = draft.to_pretty_json();
        let baseline = draft.clone();
        let validation = validate_studio_config(&draft);
        Self {
            is_new: true,
            draft,
            baseline,
            baseline_raw,
            external_ack: None,
            external_changed: false,
            validation,
        }
    }

    fn load_from_disk(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
        let config = EditableBasaltConfig::from_json_str(&raw)?;
        let validation = validate_studio_config(&config);
        Ok(Self {
            is_new: false,
            draft: config.clone(),
            baseline: config,
            baseline_raw: raw,
            external_ack: None,
            external_changed: false,
            validation,
        })
    }

    /// Re-derives validation and external-change flags after a draft edit.
    fn refresh_derived(&mut self, disk_raw: Option<&str>) {
        self.validation = validate_studio_config(&self.draft);
        if let Some(disk) = disk_raw {
            self.external_changed =
                external_change_visible(disk, &self.baseline_raw, self.external_ack.as_deref());
        }
    }
}

/// Builds display entries for the file list, marking badges from the shell context.
#[must_use]
pub(crate) fn build_file_entries(
    files: &BTreeMap<PathBuf, StudioFile>,
    context: &StudioContext,
) -> Vec<ConfigFileEntry> {
    let effective_key = context.effective_config_path.as_deref().map(path_key);
    let default_key = context.presets.default_config_path.as_deref().map(path_key);
    let mut entries: Vec<ConfigFileEntry> = files
        .iter()
        .map(|(path, file)| {
            let key = path_key(path);
            let file_name = path
                .file_name()
                .map_or_default(|n| n.to_string_lossy().into_owned());
            ConfigFileEntry {
                path: path.clone(),
                title: friendly_title(&file_name),
                file_name,
                is_new: file.is_new,
                dirty: file.is_new || file.draft != file.baseline,
                external_changed: file.external_changed,
                has_errors: !file.validation.is_clean(),
                is_effective: effective_key.as_deref() == Some(key.as_str()),
                is_default_preset: default_key.as_deref() == Some(key.as_str()),
            }
        })
        .collect();
    entries.sort_by(|a, b| {
        a.title
            .to_lowercase()
            .cmp(&b.title.to_lowercase())
            .then_with(|| a.file_name.cmp(&b.file_name))
    });
    entries
}

/// Active editor mode inside the studio.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum StudioMode {
    /// Typed form for common Basalt v2 knobs.
    #[default]
    Form,
    /// Direct JSON text editing with apply-to-form.
    Json,
}

/// Which dropdown inside the studio form is currently expanded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StudioDropdown {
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

/// Which comparison the diff modal currently shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DiffMode {
    /// Baseline vs. draft, reviewed before saving.
    Save,
    /// Disk content vs. draft, reviewed after an external modification.
    External,
}

/// Model-scoped Config Studio page entity.
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent UI toggles; grouping them would obscure single-flag updates"
)]
pub(crate) struct ConfigStudio {
    context: StudioContext,
    files: BTreeMap<PathBuf, StudioFile>,
    selected: Option<PathBuf>,
    mode: StudioMode,
    json_collapsed: bool,
    open_dropdown: Option<StudioDropdown>,
    gpus: Vec<GpuChoice>,
    alias_input: Entity<TextInput>,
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
    json_edit_input: Entity<TextInput>,
    json_edit_error: Option<String>,
    search_input: Entity<TextInput>,
    search_query: String,
    diff_mode: Option<DiffMode>,
    new_modal_open: bool,
    new_name_input: Entity<TextInput>,
    new_source_copy: bool,
    name_focus_pending: bool,
    notice: Option<String>,
    alias_events: Arc<Mutex<Vec<ConfigAliasChange>>>,
    preset_binding_requests: Arc<Mutex<Vec<PresetBindingRequest>>>,
    last_refresh: Instant,
    back_requested: bool,
}

impl ConfigStudio {
    /// Creates the studio entity with shared event channels.
    #[expect(
        clippy::similar_names,
        reason = "parallel *_input bindings, one per sampling knob"
    )]
    pub(crate) fn new(
        alias_events: Arc<Mutex<Vec<ConfigAliasChange>>>,
        preset_binding_requests: Arc<Mutex<Vec<PresetBindingRequest>>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mk = |id: &'static str, placeholder: String, cx: &mut Context<Self>| {
            cx.new(|cx| TextInput::new(id, String::new(), placeholder, cx))
        };
        let alias_input = mk(
            "cs-input-alias",
            rust_i18n::t!("config_studio.alias_placeholder").into_owned(),
            cx,
        );
        let max_context_input = mk(
            "cs-input-max-ctx",
            rust_i18n::t!("config_studio.max_ctx_placeholder").into_owned(),
            cx,
        );
        let prefill_input = mk("cs-input-prefill", "8192 / 16384".to_owned(), cx);
        let expert_cache_input = mk(
            "cs-input-expert-cache",
            rust_i18n::t!("config_studio.expert_cache_placeholder").into_owned(),
            cx,
        );
        let resident_budget_input = mk(
            "cs-input-resident-gib",
            rust_i18n::t!("config_studio.resident_budget_placeholder").into_owned(),
            cx,
        );
        let reasoning_budget_input = mk(
            "cs-input-reason-budget",
            rust_i18n::t!("config_studio.reasoning_budget_placeholder").into_owned(),
            cx,
        );
        let temperature_input = mk("cs-input-temp", "0.6".to_owned(), cx);
        let top_p_input = mk("cs-input-top-p", "0.95".to_owned(), cx);
        let top_k_input = mk("cs-input-top-k", "20".to_owned(), cx);
        let min_p_input = mk("cs-input-min-p", "0.0".to_owned(), cx);
        let rep_penalty_input = mk("cs-input-rep-pen", "1.0".to_owned(), cx);
        let json_edit_input = cx.new(|cx| {
            TextInput::new(
                "cs-input-json-edit",
                String::new(),
                rust_i18n::t!("config_studio.json_edit_placeholder").into_owned(),
                cx,
            )
            .with_multiline(true)
            .with_multiline_height(theme::s_32() * 12.0)
        });
        let search_input = mk(
            "cs-input-search",
            rust_i18n::t!("config_studio.search_placeholder").into_owned(),
            cx,
        );
        let new_name_input = mk(
            "cs-input-new-name",
            rust_i18n::t!("config_studio.new_name_placeholder").into_owned(),
            cx,
        );
        Self {
            context: StudioContext::default(),
            files: BTreeMap::new(),
            selected: None,
            mode: StudioMode::Form,
            json_collapsed: false,
            open_dropdown: None,
            gpus: Vec::new(),
            alias_input,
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
            json_edit_input,
            json_edit_error: None,
            search_input,
            search_query: String::new(),
            diff_mode: None,
            new_modal_open: false,
            new_name_input,
            new_source_copy: true,
            name_focus_pending: false,
            notice: None,
            alias_events,
            preset_binding_requests,
            last_refresh: Instant::now()
                .checked_sub(REFRESH_INTERVAL)
                .unwrap_or_else(Instant::now),
            back_requested: false,
        }
    }

    /// Takes the pending "back to models page" request set by the header button.
    pub(crate) fn take_back_request(&mut self) -> bool {
        std::mem::take(&mut self.back_requested)
    }

    /// Receives the latest read-only shell snapshot. A model switch triggers a
    /// full rescan; other changes only refresh badges on the next render.
    pub(crate) fn set_context(&mut self, context: StudioContext, cx: &mut Context<Self>) {
        let model_changed = context.model_path != self.context.model_path;
        let was_active = self.context.page_active;
        self.context = context;
        if model_changed {
            self.selected = None;
            self.mode = StudioMode::Form;
            self.open_dropdown = None;
            self.json_edit_error = None;
            self.rescan_files(cx);
            self.sync_inputs_from_selected(cx);
        } else if self.context.page_active && !was_active {
            self.last_refresh = Instant::now()
                .checked_sub(REFRESH_INTERVAL)
                .unwrap_or_else(Instant::now);
        }
        cx.notify();
    }

    /// Updates the detected GPU inventory shown in the GPU selector dropdown.
    pub(crate) fn set_gpus(&mut self, gpus: Vec<GpuChoice>, cx: &mut Context<Self>) {
        if self.gpus != gpus {
            self.gpus = gpus;
            cx.notify();
        }
    }

    /// Updates the alias shown by the studio when the shared alias store changes
    /// elsewhere (mirrors `ConfigEditorPane::sync_external_alias`).
    pub(crate) fn sync_external_alias(&mut self, path: &Path, alias: &str, cx: &mut Context<Self>) {
        if self
            .files
            .get(path)
            .is_none_or(|file| file.draft.alias == alias)
        {
            return;
        }
        let disk = Self::disk_raw_for(path);
        if self.selected.as_deref() == Some(path) {
            Self::set_text_if_differs(&self.alias_input, alias, cx);
        }
        if let Some(file) = self.files.get_mut(path) {
            alias.clone_into(&mut file.draft.alias);
            file.refresh_derived(disk.as_deref());
        }
        cx.notify();
    }

    /// Opens the new-config modal (entry point reused by the Models page later).
    pub(crate) fn begin_new_config(&mut self, cx: &mut Context<Self>) {
        self.new_modal_open = true;
        self.name_focus_pending = true;
        self.new_source_copy = self.selected.is_some();
        self.new_name_input.update(cx, |input, cx| {
            input.set_text(String::new(), cx);
        });
        cx.notify();
    }

    /// Per-tick work while the Config page is visible: input sync plus throttled
    /// directory rescan and external-change detection.
    pub(crate) fn tick(&mut self, cx: &mut Context<Self>) {
        if !self.context.page_active {
            return;
        }
        self.sync_search_query(cx);
        self.sync_draft_from_inputs(cx);
        if Instant::now().duration_since(self.last_refresh) < REFRESH_INTERVAL {
            return;
        }
        self.last_refresh = Instant::now();
        let before = self.file_signature_snapshot();
        self.rescan_files(cx);
        self.refresh_external_flags();
        if before != self.file_signature_snapshot() {
            cx.notify();
        }
    }

    fn file_signature_snapshot(&self) -> Vec<(PathBuf, bool, bool, bool)> {
        self.files
            .iter()
            .map(|(path, file)| {
                (
                    path.clone(),
                    file.is_new,
                    file.draft != file.baseline,
                    file.external_changed,
                )
            })
            .collect()
    }

    fn disk_raw_for(path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn refresh_external_flags(&mut self) {
        let files = std::mem::take(&mut self.files);
        self.files = files
            .into_iter()
            .map(|(path, mut file)| {
                if file.is_new {
                    file.external_changed = false;
                    return (path, file);
                }
                match Self::disk_raw_for(&path) {
                    Some(disk) => {
                        file.external_changed = external_change_visible(
                            &disk,
                            &file.baseline_raw,
                            file.external_ack.as_deref(),
                        );
                    }
                    None => file.external_changed = false,
                }
                (path, file)
            })
            .collect();
    }

    fn rescan_files(&mut self, cx: &mut Context<Self>) {
        let Some(model_path) = self.context.model_path.clone() else {
            self.files.retain(|_, file| file.is_new);
            self.normalize_selection(cx);
            return;
        };
        let mut owned: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
        if let Some(configs_dir) = self.context.configs_dir.clone()
            && let Ok(read_dir) = std::fs::read_dir(configs_dir)
        {
            for entry in read_dir.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let raw = std::fs::read_to_string(&path).ok();
                let owned_model = raw.as_deref().and_then(config_model_path);
                owned.push((path, owned_model));
            }
        }
        let owned_set: BTreeSet<PathBuf> = filter_owned_configs(&model_path, owned)
            .into_iter()
            .collect();
        self.files
            .retain(|path, file| owned_set.contains(path) || file.is_new);
        for path in owned_set {
            if self.files.contains_key(&path) {
                continue;
            }
            let file = StudioFile::load_from_disk(&path).unwrap_or_else(|_| {
                // Unparseable files stay visible so the user can fix them.
                let raw = std::fs::read_to_string(&path).unwrap_or_default();
                let draft = EditableBasaltConfig::from_json_str(&raw)
                    .unwrap_or_else(|_| EditableBasaltConfig::default_for_model(None));
                let validation = validate_studio_config(&draft);
                StudioFile {
                    is_new: false,
                    draft: draft.clone(),
                    baseline: draft,
                    baseline_raw: raw,
                    external_ack: None,
                    external_changed: false,
                    validation,
                }
            });
            self.files.insert(path, file);
        }
        self.normalize_selection(cx);
    }

    fn normalize_selection(&mut self, cx: &mut Context<Self>) {
        let valid = self
            .selected
            .as_ref()
            .is_some_and(|path| self.files.contains_key(path));
        if !valid {
            self.selected = self.first_sorted_path();
            self.open_dropdown = None;
            self.sync_inputs_from_selected(cx);
        }
    }

    fn first_sorted_path(&self) -> Option<PathBuf> {
        build_file_entries(&self.files, &self.context)
            .first()
            .map(|entry| entry.path.clone())
    }

    fn set_text_if_differs(input: &Entity<TextInput>, value: &str, cx: &mut Context<Self>) {
        if input.read(cx).text() != value {
            input.update(cx, |i, cx| i.set_text(value, cx));
        }
    }

    fn sync_inputs_from_selected(&mut self, cx: &mut Context<Self>) {
        let Some(file) = self.selected_file() else {
            return;
        };
        let pairs: Vec<(&Entity<TextInput>, String)> = vec![
            (&self.alias_input, file.draft.alias.clone()),
            (&self.max_context_input, file.draft.max_context.clone()),
            (&self.prefill_input, file.draft.prefill.clone()),
            (&self.expert_cache_input, file.draft.expert_cache.clone()),
            (
                &self.resident_budget_input,
                file.draft.resident_budget_gib.clone(),
            ),
            (
                &self.reasoning_budget_input,
                file.draft.reasoning_budget_tokens.clone(),
            ),
            (&self.temperature_input, file.draft.temperature.clone()),
            (&self.top_p_input, file.draft.top_p.clone()),
            (&self.top_k_input, file.draft.top_k.clone()),
            (&self.min_p_input, file.draft.min_p.clone()),
            (
                &self.rep_penalty_input,
                file.draft.repetition_penalty.clone(),
            ),
        ];
        for (input, value) in pairs {
            Self::set_text_if_differs(input, &value, cx);
        }
    }

    fn selected_file(&self) -> Option<&StudioFile> {
        self.selected.as_ref().and_then(|path| self.files.get(path))
    }

    fn selected_file_mut(&mut self) -> Option<&mut StudioFile> {
        let path = self.selected.clone()?;
        self.files.get_mut(&path)
    }

    fn sync_search_query(&mut self, cx: &mut Context<Self>) {
        let query = self.search_input.read(cx).text().to_owned();
        if query != self.search_query {
            self.search_query = query;
            cx.notify();
        }
    }

    fn sync_draft_from_inputs(&mut self, cx: &mut Context<Self>) {
        // Entities are cloned up front so the pairs outlive the &mut self borrows.
        let pairs: Vec<(Entity<TextInput>, &'static str)> = vec![
            (self.alias_input.clone(), "alias"),
            (self.max_context_input.clone(), "max-context"),
            (self.prefill_input.clone(), "prefill"),
            (self.expert_cache_input.clone(), "expert-cache"),
            (self.resident_budget_input.clone(), "resident-budget-gib"),
            (
                self.reasoning_budget_input.clone(),
                "reasoning-budget-tokens",
            ),
            (self.temperature_input.clone(), "temperature"),
            (self.top_p_input.clone(), "top-p"),
            (self.top_k_input.clone(), "top-k"),
            (self.min_p_input.clone(), "min-p"),
            (self.rep_penalty_input.clone(), "repetition-penalty"),
        ];
        let changed = pairs.iter().any(|(input, key)| {
            let raw = input.read(cx).text();
            self.selected_file()
                .is_some_and(|file| raw.trim() != field_value(&file.draft, key))
        });
        if !changed {
            return;
        }
        let disk = self
            .selected
            .as_ref()
            .and_then(|path| Self::disk_raw_for(path));
        if let Some(file) = self.selected_file_mut() {
            for (input, key) in &pairs {
                let raw = input.read(cx).text();
                set_field_value(&mut file.draft, key, raw);
            }
            file.refresh_derived(disk.as_deref());
        }
        cx.notify();
    }

    fn toggle_dropdown(&mut self, target: StudioDropdown, cx: &mut Context<Self>) {
        self.open_dropdown = if self.open_dropdown == Some(target) {
            None
        } else {
            Some(target)
        };
        cx.notify();
    }

    fn select_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.selected = Some(path);
        self.open_dropdown = None;
        self.json_edit_error = None;
        self.diff_mode = None;
        self.sync_inputs_from_selected(cx);
        cx.notify();
    }

    fn reload_selected_from_disk(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        match StudioFile::load_from_disk(&path) {
            Ok(file) => {
                self.files.insert(path, file);
                self.sync_inputs_from_selected(cx);
                self.notice = Some(rust_i18n::t!("config_studio.reloaded_notice").into_owned());
            }
            Err(err) => {
                self.notice = Some(err);
            }
        }
        cx.notify();
    }

    fn keep_external_edits(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        let disk = Self::disk_raw_for(&path);
        if let (Some(file), Some(disk)) = (self.files.get_mut(&path), disk) {
            file.external_ack = Some(disk);
            file.external_changed = false;
        }
        cx.notify();
    }

    fn revert_selected(&mut self, cx: &mut Context<Self>) {
        if self.selected_file().is_none() {
            return;
        }
        let disk = self
            .selected
            .as_ref()
            .and_then(|path| Self::disk_raw_for(path));
        if let Some(file) = self.selected_file_mut() {
            file.draft = file.baseline.clone();
            file.refresh_derived(disk.as_deref());
        }
        self.sync_inputs_from_selected(cx);
        self.notice = Some(rust_i18n::t!("config_studio.reverted_notice").into_owned());
        cx.notify();
    }

    fn open_diff_modal(&mut self, mode: DiffMode, cx: &mut Context<Self>) {
        self.diff_mode = Some(mode);
        cx.notify();
    }

    fn close_diff_modal(&mut self, cx: &mut Context<Self>) {
        self.diff_mode = None;
        cx.notify();
    }

    fn confirm_save(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        let save_result = self.selected_file_mut().map(|file| {
            if !file.validation.is_clean() {
                return None;
            }
            match file.draft.save_to_path(&path) {
                Ok(()) => {
                    let saved_text = file.draft.to_pretty_json();
                    let alias = file.draft.alias.clone();
                    file.is_new = false;
                    file.baseline = file.draft.clone();
                    file.baseline_raw = saved_text;
                    file.external_ack = None;
                    file.external_changed = false;
                    Some(Ok(alias))
                }
                Err(err) => Some(Err(err)),
            }
        });
        match save_result {
            Some(Some(Ok(alias))) => {
                self.alias_events.lock().push(ConfigAliasChange {
                    config_path: path.clone(),
                    alias,
                });
                self.diff_mode = None;
                self.notice = Some(format!(
                    "{} {}",
                    rust_i18n::t!("config_studio.saved_notice"),
                    path.display()
                ));
            }
            Some(Some(Err(err))) => {
                self.notice = Some(err);
            }
            _ => {}
        }
        cx.notify();
    }

    fn create_new_config(&mut self, cx: &mut Context<Self>) {
        let name = self.new_name_input.read(cx).text().trim().to_owned();
        if name.is_empty() {
            return;
        }
        let Some(model_path) = self.context.model_path.clone() else {
            return;
        };
        let configs_dir = self
            .context
            .configs_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from("profile/configs"));
        let taken: BTreeSet<String> = self
            .files
            .keys()
            .filter_map(|path| path.file_name().map(|n| n.to_string_lossy().into_owned()))
            .chain(
                std::fs::read_dir(&configs_dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter_map(|entry| entry.file_name().into_string().ok()),
            )
            .collect();
        let file_name = build_config_file_name(Some(&model_path), &name, &taken);
        let path = configs_dir.join(&file_name);
        let current_alias = self
            .selected_file()
            .map_or_default(|file| file.draft.alias.trim().to_owned());
        let mut draft = if self.new_source_copy {
            match self.selected_file() {
                Some(source) => source.draft.clone(),
                None => Self::blank_draft(&model_path, &current_alias),
            }
        } else {
            Self::blank_draft(&model_path, &current_alias)
        };
        draft.set_model_path(&model_path);
        let file = StudioFile::new_draft(draft);
        self.files.insert(path.clone(), file);
        self.selected = Some(path);
        self.new_modal_open = false;
        self.mode = StudioMode::Form;
        self.sync_inputs_from_selected(cx);
        self.notice = Some(rust_i18n::t!("config_studio.new_created_notice").into_owned());
        cx.notify();
    }

    fn blank_draft(model_path: &Path, alias: &str) -> EditableBasaltConfig {
        let mut draft = EditableBasaltConfig::default_for_model(Some(model_path));
        if !alias.is_empty() {
            alias.clone_into(&mut draft.alias);
        }
        draft
    }

    fn bind_current_to_default_preset(&mut self, cx: &mut Context<Self>) {
        let (Some(path), Some(model), Some(preset_name)) = (
            self.selected.clone(),
            self.context.model_path.clone(),
            self.context.presets.default_name.clone(),
        ) else {
            return;
        };
        self.preset_binding_requests
            .lock()
            .push(PresetBindingRequest {
                model_path: model,
                preset_name,
                config_path: path,
            });
        self.notice = Some(rust_i18n::t!("config_studio.bound_notice").into_owned());
        cx.notify();
    }
}

impl ConfigStudio {
    fn can_save(&self) -> bool {
        self.selected_file().is_some_and(|file| {
            (file.is_new || file.draft != file.baseline) && file.validation.is_clean()
        })
    }

    fn is_dirty_selected(&self) -> bool {
        self.selected_file()
            .is_some_and(|file| file.is_new || file.draft != file.baseline)
    }

    fn selected_path_label(&self) -> String {
        self.selected
            .as_deref()
            .map_or_else(String::new, |p| p.display().to_string())
    }

    fn disk_config_for_selected(&self) -> Option<EditableBasaltConfig> {
        let path = self.selected.as_deref()?;
        let raw = std::fs::read_to_string(path).ok()?;
        EditableBasaltConfig::from_json_str(&raw).ok()
    }

    fn render_page_header(cx: &mut Context<Self>) -> gpui::Div {
        let mut header = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_end()
            .justify_between()
            .gap(theme::s_12())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_2())
                    .child(
                        theme::type_page_title(div())
                            .child(rust_i18n::t!("config_studio.title").into_owned()),
                    )
                    .child(
                        theme::type_detail(div())
                            .child(rust_i18n::t!("config_studio.subtitle").into_owned()),
                    ),
            );

        let actions = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(theme::s_8())
            .child(
                Button::new(
                    "cs-btn-back",
                    rust_i18n::t!("config_studio.back_to_models").into_owned(),
                )
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Small)
                .on_click(cx.listener(|this, _event, _window, _cx| {
                    this.back_requested = true;
                })),
            )
            .child(
                Button::new(
                    "cs-btn-new",
                    rust_i18n::t!("config_studio.new_config").into_owned(),
                )
                .variant(ButtonVariant::Primary)
                .size(ButtonSize::Small)
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.begin_new_config(cx);
                })),
            );
        header = header.child(actions);
        header
    }

    #[expect(
        clippy::too_many_lines,
        reason = "single layout builder for the filtered file list"
    )]
    fn render_file_list(
        &self,
        entries: &[&ConfigFileEntry],
        layout: &StudioLayout,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let group_label = rust_i18n::t!("config_studio.file_group")
            .replace("{model}", &self.context.model_name)
            .replace("{count}", &entries.len().to_string());

        let mut list = div()
            .flex()
            .flex_col()
            .gap(theme::s_8())
            .w(px(layout.list_width))
            .max_w(px(layout.list_width))
            .min_w_0()
            .child(self.search_input.clone())
            .child(theme::type_detail(div()).child(group_label));

        if entries.is_empty() {
            let empty_desc = if self.context.model_path.is_none() {
                rust_i18n::t!("config_studio.empty_no_model").into_owned()
            } else {
                rust_i18n::t!("config_studio.empty_no_files").into_owned()
            };
            list = list.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_4())
                    .p(theme::s_12())
                    .bg(theme::wash())
                    .border(theme::border_1())
                    .border_color(theme::line())
                    .rounded(theme::r_8())
                    .child(theme::type_detail(div()).child(empty_desc)),
            );
        }

        for (idx, entry) in entries.iter().enumerate() {
            let entry = (*entry).clone();
            let selected = self.selected.as_deref() == Some(entry.path.as_path());
            let mut row = div()
                .id(format!("cs-file-row-{idx}"))
                .flex()
                .flex_col()
                .gap(theme::s_4())
                .p(theme::s_8())
                .bg(if selected {
                    theme::wash_strong()
                } else {
                    theme::surface()
                })
                .border(theme::border_1())
                .border_color(if selected {
                    theme::signal_line()
                } else {
                    theme::line()
                })
                .rounded(theme::r_8())
                .cursor_pointer()
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.select_file(entry.path.clone(), cx);
                }))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(theme::s_6())
                        .child(theme::type_dense(div()).child(entry.title.clone())),
                )
                .child(
                    theme::type_mono(div())
                        .text_size(theme::fs_11())
                        .text_color(theme::text_muted())
                        .child(entry.file_name.clone()),
                );

            let mut badges: Vec<gpui::Div> = Vec::new();
            if entry.is_effective {
                badges.push(Self::badge(
                    rust_i18n::t!("config_studio.badge_effective").into_owned(),
                    theme::synced(),
                ));
            }
            if entry.is_default_preset {
                badges.push(Self::badge(
                    rust_i18n::t!("config_studio.badge_default").into_owned(),
                    theme::signal(),
                ));
            }
            if entry.external_changed {
                badges.push(Self::badge(
                    rust_i18n::t!("config_studio.badge_external").into_owned(),
                    theme::metric_vram(),
                ));
            }
            if entry.dirty {
                badges.push(Self::badge(
                    rust_i18n::t!("config_studio.badge_unsaved").into_owned(),
                    theme::text_muted(),
                ));
            }
            if entry.has_errors {
                badges.push(Self::badge(
                    rust_i18n::t!("config_studio.badge_errors").into_owned(),
                    theme::danger(),
                ));
            }
            if !badges.is_empty() {
                let badge_row = div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(theme::s_4())
                    .children(badges);
                row = row.child(badge_row);
            }
            list = list.child(row);
        }
        list
    }

    fn badge(label: String, color: gpui::Hsla) -> gpui::Div {
        theme::type_caption(div()).text_color(color).child(label)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "assembles the whole editor pane: header, form, JSON preview, status bar"
    )]
    fn render_editor(&mut self, layout: &StudioLayout, cx: &mut Context<Self>) -> gpui::Div {
        let Some(path) = self.selected.clone() else {
            return div().flex_1().min_w_0();
        };
        let (title, path_label, dirty, external_changed, diff_count) = {
            let Some(file) = self.selected_file() else {
                return div().flex_1().min_w_0();
            };
            let file_name = path
                .file_name()
                .map_or_default(|n| n.to_string_lossy().into_owned());
            (
                friendly_title(&file_name),
                path.display().to_string(),
                file.is_new || file.draft != file.baseline,
                file.external_changed,
                changed_field_keys(&file.baseline, &file.draft).len(),
            )
        };

        let mode_track = segmented_track()
            .child(
                SegmentOption::new(
                    "cs-mode-form",
                    rust_i18n::t!("config_editor.mode_form").into_owned(),
                    self.mode == StudioMode::Form,
                )
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.mode = StudioMode::Form;
                    this.sync_inputs_from_selected(cx);
                    cx.notify();
                })),
            )
            .child(
                SegmentOption::new(
                    "cs-mode-json",
                    rust_i18n::t!("config_editor.mode_json").into_owned(),
                    self.mode == StudioMode::Json,
                )
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.sync_draft_from_inputs(cx);
                    this.mode = StudioMode::Json;
                    let pretty = this
                        .selected_file()
                        .map_or_default(|file| file.draft.to_pretty_json());
                    this.json_edit_error = None;
                    this.json_edit_input
                        .update(cx, |input, cx| input.set_text(pretty, cx));
                    cx.notify();
                })),
            );

        let actions = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(theme::s_6())
            .when(self.mode == StudioMode::Form, |el| {
                // The preview column disappears entirely once collapsed, so this
                // header button is the only remaining affordance to expand it.
                let toggle_label = if self.json_collapsed {
                    rust_i18n::t!("config_studio.expand_json").into_owned()
                } else {
                    rust_i18n::t!("config_studio.collapse_json").into_owned()
                };
                el.child(
                    Button::new("cs-btn-json-toggle-actions", toggle_label)
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.json_collapsed = !this.json_collapsed;
                            cx.notify();
                        })),
                )
            })
            .child(
                Button::new(
                    "cs-btn-diff",
                    rust_i18n::t!("config_studio.view_diff")
                        .replace("{n}", &diff_count.to_string()),
                )
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Small)
                .disabled(diff_count == 0)
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.open_diff_modal(DiffMode::Save, cx);
                })),
            )
            .child(
                Button::new(
                    "cs-btn-revert",
                    rust_i18n::t!("config_studio.revert_action").into_owned(),
                )
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Small)
                .disabled(!dirty)
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.revert_selected(cx);
                })),
            )
            .child(
                Button::new(
                    "cs-btn-save",
                    rust_i18n::t!("config_studio.save_action").into_owned(),
                )
                .variant(ButtonVariant::Primary)
                .size(ButtonSize::Small)
                .tooltip(rust_i18n::t!("config_studio.save_tooltip").into_owned())
                .disabled(!self.can_save())
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.open_diff_modal(DiffMode::Save, cx);
                })),
            );

        let header = div().flex().flex_col().gap(theme::s_6()).child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(theme::s_8())
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(theme::s_2())
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(theme::s_6())
                                .child(theme::type_card_heading(div()).child(title))
                                .when(dirty, |el| {
                                    el.child(
                                        theme::type_caption(div())
                                            .text_color(theme::signal())
                                            .child(
                                                rust_i18n::t!("config_studio.badge_unsaved")
                                                    .into_owned(),
                                            ),
                                    )
                                }),
                        )
                        .child(
                            theme::type_mono(div())
                                .text_size(theme::fs_11())
                                .text_color(theme::text_muted())
                                .child(path_label),
                        ),
                )
                .child(mode_track)
                .child(actions),
        );

        let mut card = Card::new().child(header);
        if external_changed {
            card = card.child(Self::render_external_banner(cx));
        }
        match self.mode {
            StudioMode::Form => {
                let form_col = div().flex_1().min_w_0().child(self.render_form(cx));
                if self.json_collapsed {
                    card = card.child(form_col);
                } else {
                    // The prototype shows the form and the live JSON preview side by
                    // side; narrow viewports fall back to a vertical stack so neither
                    // column gets squeezed.
                    let preview_col = div().flex_1().min_w_0().child(self.render_json_preview(cx));
                    let body = if layout.editor_stacked {
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme::s_16())
                            .w_full()
                            .min_w_0()
                    } else {
                        div()
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(theme::s_16())
                            .w_full()
                            .min_w_0()
                    };
                    card = card.child(body.child(form_col).child(preview_col));
                }
            }
            StudioMode::Json => card = card.child(self.render_json_mode(cx)),
        }
        card = card.child(self.render_status_bar(cx));

        div()
            .flex_1()
            .min_w_0()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                let keystroke = &event.keystroke;
                if (keystroke.modifiers.control || keystroke.modifiers.platform)
                    && matches!(keystroke.key.as_str(), "s" | "S")
                    && this.can_save()
                {
                    this.open_diff_modal(DiffMode::Save, cx);
                }
            }))
            .child(card)
    }

    fn render_external_banner(cx: &mut Context<Self>) -> gpui::Div {
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(theme::s_8())
            .p(theme::s_12())
            .bg(theme::wash())
            .border(theme::border_1())
            .border_color(theme::line_strong())
            .rounded(theme::r_8())
            .child(
                theme::type_detail(div())
                    .child(rust_i18n::t!("config_studio.external_banner").into_owned()),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme::s_6())
                    .child(
                        Button::new(
                            "cs-ext-diff",
                            rust_i18n::t!("config_studio.external_view_diff").into_owned(),
                        )
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.open_diff_modal(DiffMode::External, cx);
                            },
                        )),
                    )
                    .child(
                        Button::new(
                            "cs-ext-reload",
                            rust_i18n::t!("config_studio.external_reload").into_owned(),
                        )
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.reload_selected_from_disk(cx);
                            },
                        )),
                    )
                    .child(
                        Button::new(
                            "cs-ext-keep",
                            rust_i18n::t!("config_studio.external_keep").into_owned(),
                        )
                        .variant(ButtonVariant::Primary)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.keep_external_edits(cx);
                            },
                        )),
                    ),
            )
    }

    fn render_status_bar(&self, _cx: &mut Context<Self>) -> gpui::Div {
        let Some(file) = self.selected_file() else {
            return div();
        };
        let validation = &file.validation;
        if validation.is_clean() && validation.warnings.is_empty() {
            return theme::type_detail(div())
                .text_color(theme::synced())
                .child(rust_i18n::t!("config_studio.status_ok").into_owned());
        }
        if validation.is_clean() {
            return theme::type_detail(div())
                .text_color(theme::text_muted())
                .child(
                    rust_i18n::t!("config_studio.status_warnings")
                        .replace("{m}", &validation.warnings.len().to_string()),
                );
        }
        theme::type_detail(div()).text_color(theme::danger()).child(
            rust_i18n::t!("config_studio.status_errors")
                .replace("{n}", &validation.errors.len().to_string())
                .replace("{m}", &validation.warnings.len().to_string()),
        )
    }

    #[expect(
        clippy::too_many_lines,
        reason = "renders every grouped form section with its inputs and dropdowns"
    )]
    fn render_form(&mut self, cx: &mut Context<Self>) -> gpui::Div {
        let changed: BTreeSet<String> = match self.selected_file() {
            Some(file) => changed_field_keys(&file.baseline, &file.draft)
                .into_iter()
                .collect(),
            None => BTreeSet::new(),
        };
        let validation = match self.selected_file() {
            Some(file) => file.validation.clone(),
            None => StudioValidation::default(),
        };
        let error_for = |key: &str| validation.error_for(key).map(issue_text_by_key);
        let auto = auto_label();
        let off = off_label();

        let base_section = div()
            .flex()
            .flex_col()
            .gap(theme::s_8())
            .child(
                theme::type_card_heading(div())
                    .child(rust_i18n::t!("config_studio.section_base").into_owned()),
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
                    .child(Self::field_box(
                        rust_i18n::t!("config_studio.alias_label").into_owned(),
                        self.alias_input.clone(),
                        changed.contains("alias"),
                        error_for("alias"),
                    ))
                    .child(self.render_gpu_dropdown(cx))
                    .child(self.render_string_dropdown(
                        "cs-dd-gpumode",
                        rust_i18n::t!("config_studio.gpu_mode_label").into_owned(),
                        StudioDropdown::GpuMode,
                        self.selected_gpu_mode(),
                        &[
                            ("", auto.as_str()),
                            ("peer", "peer"),
                            ("split", "split"),
                            ("tensor", "tensor"),
                            ("pool", "pool"),
                        ],
                        "gpu-mode",
                        cx,
                    ))
                    .child(self.render_string_dropdown(
                        "cs-dd-kv",
                        rust_i18n::t!("models.kv_label").into_owned(),
                        StudioDropdown::Kv,
                        self.selected_kv(),
                        &[
                            ("", auto.as_str()),
                            ("fp16", "fp16"),
                            ("int8", "int8"),
                            ("fp8", "fp8"),
                            ("nvfp4", "nvfp4"),
                            ("k8v4", "k8v4"),
                            ("k8v5", "k8v5"),
                        ],
                        "kv",
                        cx,
                    ))
                    .child(self.render_string_dropdown(
                        "cs-dd-drafter",
                        rust_i18n::t!("models.drafter_label").into_owned(),
                        StudioDropdown::Drafter,
                        self.selected_drafter(),
                        &[
                            ("", auto.as_str()),
                            ("mtp", "mtp"),
                            ("dflash2", "dflash2"),
                            ("dmtp", "dmtp"),
                        ],
                        "drafter",
                        cx,
                    ))
                    .child(self.render_string_dropdown(
                        "cs-dd-vision",
                        rust_i18n::t!("models.vision_label").into_owned(),
                        StudioDropdown::Vision,
                        self.selected_vision(),
                        &[("", off.as_str()), ("dynamic", "dynamic"), ("cpu", "cpu")],
                        "vision",
                        cx,
                    )),
            );

        let mem_section = div()
            .flex()
            .flex_col()
            .gap(theme::s_8())
            .child(
                theme::type_card_heading(div())
                    .child(rust_i18n::t!("config_studio.section_mem").into_owned()),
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
                    .child(Self::field_box(
                        rust_i18n::t!("config_editor.max_ctx_label").into_owned(),
                        self.max_context_input.clone(),
                        changed.contains("max-context"),
                        error_for("max-context"),
                    ))
                    .child(Self::field_box(
                        rust_i18n::t!("config_studio.prefill_label").into_owned(),
                        self.prefill_input.clone(),
                        changed.contains("prefill"),
                        error_for("prefill"),
                    ))
                    .child(Self::field_box(
                        rust_i18n::t!("config_editor.expert_cache_label").into_owned(),
                        self.expert_cache_input.clone(),
                        changed.contains("expert-cache"),
                        error_for("expert-cache"),
                    ))
                    .child(Self::field_box(
                        rust_i18n::t!("config_studio.resident_budget_label").into_owned(),
                        self.resident_budget_input.clone(),
                        changed.contains("resident-budget-gib"),
                        error_for("resident-budget-gib"),
                    ))
                    .child(self.render_string_dropdown(
                        "cs-dd-effort",
                        rust_i18n::t!("chat.effort_label").into_owned(),
                        StudioDropdown::ReasoningEffort,
                        self.selected_reasoning_effort(),
                        &[
                            ("", auto.as_str()),
                            ("none", "none"),
                            ("low", "low"),
                            ("medium", "medium"),
                            ("high", "high"),
                            ("xhigh", "xhigh"),
                            ("max", "max"),
                        ],
                        "reasoning-effort",
                        cx,
                    ))
                    .child(Self::field_box(
                        rust_i18n::t!("config_studio.reasoning_budget_label").into_owned(),
                        self.reasoning_budget_input.clone(),
                        changed.contains("reasoning-budget-tokens"),
                        error_for("reasoning-budget-tokens"),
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
                    .child(self.render_bool_dropdown(
                        "cs-dd-fit",
                        rust_i18n::t!("config_studio.fit_max_tokens_label").into_owned(),
                        StudioDropdown::FitMaxTokens,
                        self.selected_fit_max_tokens(),
                        "fit-max-tokens",
                        cx,
                    ))
                    .child(self.render_bool_dropdown(
                        "cs-dd-mmap",
                        rust_i18n::t!("config_studio.mmap_experts_label").into_owned(),
                        StudioDropdown::MmapExperts,
                        self.selected_mmap_experts(),
                        "mmap-experts",
                        cx,
                    ))
                    .child(self.render_bool_dropdown(
                        "cs-dd-resident",
                        rust_i18n::t!("config_studio.resident_experts_label").into_owned(),
                        StudioDropdown::ResidentExperts,
                        self.selected_resident_experts(),
                        "resident-experts",
                        cx,
                    )),
            );

        let sampling_section = div()
            .flex()
            .flex_col()
            .gap(theme::s_8())
            .child(
                theme::type_card_heading(div())
                    .child(rust_i18n::t!("config_studio.section_sampling").into_owned()),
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
                    .child(Self::field_box(
                        rust_i18n::t!("config_studio.temperature_label").into_owned(),
                        self.temperature_input.clone(),
                        changed.contains("temperature"),
                        error_for("temperature"),
                    ))
                    .child(Self::field_box(
                        rust_i18n::t!("config_studio.top_p_label").into_owned(),
                        self.top_p_input.clone(),
                        changed.contains("top-p"),
                        error_for("top-p"),
                    ))
                    .child(Self::field_box(
                        rust_i18n::t!("config_studio.top_k_label").into_owned(),
                        self.top_k_input.clone(),
                        changed.contains("top-k"),
                        error_for("top-k"),
                    ))
                    .child(Self::field_box(
                        rust_i18n::t!("config_studio.min_p_label").into_owned(),
                        self.min_p_input.clone(),
                        changed.contains("min-p"),
                        error_for("min-p"),
                    ))
                    .child(Self::field_box(
                        rust_i18n::t!("config_studio.rep_penalty_label").into_owned(),
                        self.rep_penalty_input.clone(),
                        changed.contains("repetition-penalty"),
                        error_for("repetition-penalty"),
                    )),
            );

        div()
            .flex()
            .flex_col()
            .gap(theme::s_16())
            .child(base_section)
            .child(mem_section)
            .child(sampling_section)
    }

    fn field_box(
        label: String,
        input: Entity<TextInput>,
        changed: bool,
        error: Option<String>,
    ) -> gpui::Div {
        let mut label_row = theme::type_detail(div()).child(label);
        if changed {
            label_row = label_row.child(
                theme::type_caption(div())
                    .text_color(theme::signal())
                    .child(" \u{25cf}"),
            );
        }
        let mut col = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(theme::s_32() * 5.0)
            .gap(theme::s_4())
            .child(label_row)
            .child(input);
        if let Some(error) = error {
            col = col.child(
                theme::type_caption(div())
                    .text_color(theme::danger())
                    .child(error),
            );
        }
        col
    }

    fn selected_string_field(&self, key: &str) -> String {
        self.selected_file()
            .map_or_default(|file| field_value(&file.draft, key))
    }

    fn selected_bool_field(&self, key: &str) -> Option<bool> {
        self.selected_file()
            .and_then(|file| parse_optional_bool(&field_value(&file.draft, key)))
    }

    fn selected_gpu_mode(&self) -> String {
        self.selected_string_field("gpu-mode")
    }
    fn selected_kv(&self) -> String {
        self.selected_string_field("kv")
    }
    fn selected_drafter(&self) -> String {
        self.selected_string_field("drafter")
    }
    fn selected_vision(&self) -> String {
        self.selected_string_field("vision")
    }
    fn selected_reasoning_effort(&self) -> String {
        self.selected_string_field("reasoning-effort")
    }
    fn selected_fit_max_tokens(&self) -> Option<bool> {
        self.selected_bool_field("fit-max-tokens")
    }
    fn selected_mmap_experts(&self) -> Option<bool> {
        self.selected_bool_field("mmap-experts")
    }
    fn selected_resident_experts(&self) -> Option<bool> {
        self.selected_bool_field("resident-experts")
    }

    fn apply_dropdown_value(&mut self, key: &str, value: String, cx: &mut Context<Self>) {
        if let Some(file) = self.selected_file_mut() {
            set_field_value(&mut file.draft, key, &value);
            file.refresh_derived(None);
        }
        cx.notify();
    }
    fn render_gpu_dropdown(&mut self, cx: &mut Context<Self>) -> gpui::Div {
        let is_open = self.open_dropdown == Some(StudioDropdown::Gpu);
        let current = self.selected_string_field("gpu");
        let all_label = rust_i18n::t!("config_editor.gpu_all").into_owned();
        let current_display = if current.is_empty() {
            auto_label()
        } else if current.eq_ignore_ascii_case("all") {
            all_label.clone()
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
            .min_w(theme::s_32() * 5.0)
            .gap(theme::s_4())
            .child(
                theme::type_detail(div())
                    .child(rust_i18n::t!("config_editor.gpu_picker_label").into_owned()),
            )
            .child(
                div().flex().items_center().child(
                    Button::new("cs-dd-gpu-trigger", format!("{current_display} \u{25be}"))
                        .variant(if is_open {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Standard
                        })
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.toggle_dropdown(StudioDropdown::Gpu, cx);
                        })),
                ),
            );

        if is_open {
            let mut choices: Vec<(String, String)> = vec![(String::new(), auto_label())];
            for gpu in &self.gpus {
                let gib = gpu.vram_total_mib as f64 / 1024.0;
                choices.push((
                    gpu.index.to_string(),
                    format!("GPU {} · {} ({gib:.1} GiB)", gpu.index, gpu.name),
                ));
            }
            if self.gpus.len() > 1 {
                choices.push(("all".to_owned(), all_label));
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
                let prefix = if selected { "\u{2713} " } else { "   " };
                menu = menu.child(
                    Button::new(format!("cs-dd-gpu-opt-{idx}"), format!("{prefix}{label}"))
                        .variant(if selected {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Subtle
                        })
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            this.apply_dropdown_value("gpu", val.clone(), cx);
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
        &mut self,
        id_prefix: &'static str,
        label: String,
        kind: StudioDropdown,
        current: String,
        options: &[(&str, &str)],
        key: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let is_open = self.open_dropdown == Some(kind);
        let current_display = options
            .iter()
            .find(|(val, _)| val.eq_ignore_ascii_case(&current))
            .map_or_else(|| current.clone(), |(_, text)| (*text).to_owned());

        let mut col = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .min_w(theme::s_20() * 7.0)
            .gap(theme::s_4())
            .child(theme::type_detail(div()).child(label))
            .child(
                div().flex().items_center().child(
                    Button::new(
                        format!("{id_prefix}-trigger"),
                        format!("{current_display} \u{25be}"),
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
                let selected = val.eq_ignore_ascii_case(&current);
                let prefix = if selected { "\u{2713} " } else { "   " };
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
                            this.apply_dropdown_value(key, owned_val.clone(), cx);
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
        &mut self,
        id_prefix: &'static str,
        label: String,
        kind: StudioDropdown,
        current: Option<bool>,
        key: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let is_open = self.open_dropdown == Some(kind);
        let current_display = match current {
            None => auto_label(),
            Some(true) => "true".to_owned(),
            Some(false) => "false".to_owned(),
        };

        let mut col = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .min_w(theme::s_32() * 5.0)
            .gap(theme::s_4())
            .child(theme::type_detail(div()).child(label))
            .child(
                div().flex().items_center().child(
                    Button::new(
                        format!("{id_prefix}-trigger"),
                        format!("{current_display} \u{25be}"),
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
                (None, auto_label()),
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
                let prefix = if selected { "\u{2713} " } else { "   " };
                menu = menu.child(
                    Button::new(format!("{id_prefix}-opt-{idx}"), format!("{prefix}{text}"))
                        .variant(if selected {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Subtle
                        })
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            let value = match val {
                                None => String::new(),
                                Some(true) => "true".to_owned(),
                                Some(false) => "false".to_owned(),
                            };
                            this.apply_dropdown_value(key, value, cx);
                            this.open_dropdown = None;
                            cx.notify();
                        })),
                );
            }
            col = col.child(menu);
        }
        col
    }

    fn render_json_preview(&mut self, cx: &mut Context<Self>) -> gpui::Div {
        let pretty = match self.selected_file() {
            Some(file) => file.draft.to_pretty_json(),
            None => String::new(),
        };
        let baseline_pretty = match self.selected_file() {
            Some(file) => file.baseline.to_pretty_json(),
            None => String::new(),
        };
        let draft_lines: Vec<String> = pretty.lines().map(str::to_owned).collect();
        let baseline_lines: Vec<String> = baseline_pretty.lines().map(str::to_owned).collect();
        let marks = changed_line_marks(&baseline_lines, &draft_lines);

        let mut preview = div()
            .flex()
            .flex_col()
            .gap(theme::s_2())
            .p(theme::s_12())
            .bg(theme::wash())
            .border(theme::border_1())
            .border_color(theme::line())
            .rounded(theme::r_8());
        for (idx, line) in draft_lines.iter().enumerate() {
            let mut row = theme::type_mono(div()).text_size(theme::fs_11());
            if marks.get(idx).copied().unwrap_or(false) {
                row = row
                    .bg(theme::wash_strong())
                    .rounded(theme::r_4())
                    .px(theme::s_4());
            }
            preview = preview.child(row.child(line.clone()));
        }

        div()
            .flex()
            .flex_col()
            .gap(theme::s_6())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(theme::s_6())
                    .child(
                        theme::type_card_heading(div())
                            .child(rust_i18n::t!("config_studio.json_preview_title").into_owned()),
                    )
                    .child(
                        Button::new(
                            "cs-btn-json-toggle",
                            rust_i18n::t!("config_studio.collapse_json").into_owned(),
                        )
                        .variant(ButtonVariant::Subtle)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.json_collapsed = !this.json_collapsed;
                                cx.notify();
                            },
                        )),
                    ),
            )
            .child(preview)
    }

    fn render_json_mode(&mut self, cx: &mut Context<Self>) -> gpui::Div {
        let mut tools = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(theme::s_6());
        if let Some(err) = &self.json_edit_error {
            tools = tools.child(
                theme::type_caption(div())
                    .text_color(theme::danger())
                    .child(err.clone()),
            );
        }
        let editor_area = div()
            .flex()
            .flex_row()
            .items_start()
            .w_full()
            .min_w_0()
            .gap(theme::s_8())
            .child(div().flex_1().min_w_0().child(self.json_edit_input.clone()))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_6())
                    .child(
                        Button::new(
                            "cs-json-apply",
                            rust_i18n::t!("config_studio.apply_to_form").into_owned(),
                        )
                        .variant(ButtonVariant::Primary)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                let raw = this.json_edit_input.read(cx).text().to_owned();
                                match EditableBasaltConfig::from_json_str(&raw) {
                                    Ok(parsed) => {
                                        if let Some(file) = this.selected_file_mut() {
                                            file.draft = parsed;
                                            file.refresh_derived(None);
                                        }
                                        this.json_edit_error = None;
                                        this.sync_inputs_from_selected(cx);
                                        this.notice = Some(
                                            rust_i18n::t!("config_studio.json_applied")
                                                .into_owned(),
                                        );
                                    }
                                    Err(err) => {
                                        this.json_edit_error = Some(err);
                                    }
                                }
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        Button::new(
                            "cs-json-regen",
                            rust_i18n::t!("config_studio.regenerate_from_form").into_owned(),
                        )
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.sync_draft_from_inputs(cx);
                                let pretty = this
                                    .selected_file()
                                    .map_or_default(|file| file.draft.to_pretty_json());
                                this.json_edit_error = None;
                                this.json_edit_input
                                    .update(cx, |input, cx| input.set_text(pretty, cx));
                                cx.notify();
                            },
                        )),
                    ),
            );

        div()
            .flex()
            .flex_col()
            .gap(theme::s_8())
            .child(
                theme::type_card_heading(div())
                    .child(rust_i18n::t!("config_studio.json_edit_title").into_owned()),
            )
            .child(tools)
            .child(editor_area)
    }

    fn render_chain_card(&mut self, cx: &mut Context<Self>) -> Card {
        let model_name = if self.context.model_name.is_empty() {
            rust_i18n::t!("config_studio.chain_no_model").into_owned()
        } else {
            self.context.model_name.clone()
        };
        let model_path = self
            .context
            .model_path
            .as_deref()
            .map_or_default(|p| p.display().to_string());
        let alias = self
            .selected_file()
            .map(|file| file.draft.alias.trim().to_owned())
            .filter(|a| !a.is_empty())
            .unwrap_or_else(|| rust_i18n::t!("config_studio.value_unset").into_owned());
        let binding = match (
            &self.context.presets.default_name,
            &self.context.presets.default_config_path,
        ) {
            (Some(name), Some(path)) => format!("{name} \u{2192} {}", path.display()),
            (Some(name), None) => format!(
                "{name} \u{2192} {}",
                rust_i18n::t!("config_studio.value_unset")
            ),
            (None, _) => rust_i18n::t!("config_studio.chain_no_default").into_owned(),
        };
        let effective = self.context.effective_config_path.as_deref().map_or_else(
            || rust_i18n::t!("config_studio.chain_engine_default").into_owned(),
            |p| p.display().to_string(),
        );
        let presets_line = if self.context.presets.names.is_empty() {
            rust_i18n::t!("config_studio.chain_no_presets").into_owned()
        } else {
            rust_i18n::t!("config_studio.chain_presets")
                .replace("{names}", &self.context.presets.names.join(", "))
        };

        let can_bind = self.context.presets.default_name.is_some() && self.selected.is_some();

        let mut card = Card::new()
            .heading(rust_i18n::t!("config_studio.chain_title").into_owned())
            .child(Self::chain_row(
                rust_i18n::t!("config_studio.chain_model").into_owned(),
                &model_name,
                &model_path,
            ))
            .child(Self::chain_row(
                rust_i18n::t!("config_studio.chain_alias").into_owned(),
                &alias,
                "",
            ))
            .child(Self::chain_row(
                rust_i18n::t!("config_studio.chain_binding").into_owned(),
                &binding,
                "",
            ))
            .child(Self::chain_row(
                rust_i18n::t!("config_studio.chain_effective").into_owned(),
                &effective,
                "",
            ))
            .child(theme::type_detail(div()).child(presets_line))
            .child(
                theme::type_caption(div())
                    .text_color(theme::text_muted())
                    .child(rust_i18n::t!("config_studio.chain_order").into_owned()),
            )
            .child(
                theme::type_caption(div())
                    .text_color(theme::text_muted())
                    .child(rust_i18n::t!("config_studio.chain_scope_note").into_owned()),
            );

        let bind_button = Button::new(
            "cs-btn-bind",
            rust_i18n::t!("config_studio.bind_current").into_owned(),
        )
        .variant(ButtonVariant::Primary)
        .size(ButtonSize::Small)
        .disabled(!can_bind)
        .tooltip(if can_bind {
            rust_i18n::t!("config_studio.bind_tooltip").into_owned()
        } else {
            rust_i18n::t!("config_studio.bind_disabled_tooltip").into_owned()
        })
        .on_click(cx.listener(|this, _event, _window, cx| {
            this.bind_current_to_default_preset(cx);
        }));
        card = card.child(div().flex().flex_row().child(bind_button));
        card
    }

    fn chain_row(label: String, value: &str, detail: &str) -> gpui::Div {
        let mut row = div()
            .flex()
            .flex_row()
            .items_start()
            .gap(theme::s_8())
            .child(
                div()
                    .w(theme::s_32() * 3.0)
                    .flex_shrink_0()
                    .child(theme::type_detail(div()).child(label)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(theme::type_dense(div()).child(value.to_owned())),
            );
        if !detail.is_empty() {
            row = row.child(
                div().flex_1().min_w_0().child(
                    theme::type_mono(div())
                        .text_size(theme::fs_11())
                        .text_color(theme::text_muted())
                        .child(detail.to_owned()),
                ),
            );
        }
        row
    }

    fn render_validation_card(&mut self, cx: &mut Context<Self>) -> Card {
        let mut card =
            Card::new().heading(rust_i18n::t!("config_studio.validation_title").into_owned());

        let summary = match self.selected_file() {
            Some(file) => {
                let errors = file.validation.errors.len();
                let warnings = file.validation.warnings.len();
                if errors == 0 && warnings == 0 {
                    theme::type_detail(div())
                        .text_color(theme::synced())
                        .child(rust_i18n::t!("config_studio.status_ok").into_owned())
                } else if errors == 0 {
                    theme::type_detail(div())
                        .text_color(theme::text_muted())
                        .child(
                            rust_i18n::t!("config_studio.status_warnings")
                                .replace("{m}", &warnings.to_string()),
                        )
                } else {
                    theme::type_detail(div()).text_color(theme::danger()).child(
                        rust_i18n::t!("config_studio.status_errors")
                            .replace("{n}", &errors.to_string())
                            .replace("{m}", &warnings.to_string()),
                    )
                }
            }
            None => theme::type_detail(div())
                .text_color(theme::text_muted())
                .child(rust_i18n::t!("config_studio.empty_no_files").into_owned()),
        };
        card = card.child(summary);

        if let Some(file) = self.selected_file() {
            let mut issues = div().flex().flex_col().gap(theme::s_2());
            for issue in &file.validation.errors {
                issues = issues.child(
                    theme::type_caption(div())
                        .text_color(theme::danger())
                        .child(format!(
                            "{}: {}",
                            field_label(issue.field),
                            issue_text(issue)
                        )),
                );
            }
            for issue in &file.validation.warnings {
                issues = issues.child(
                    theme::type_caption(div())
                        .text_color(theme::text_muted())
                        .child(format!(
                            "{}: {}",
                            field_label(issue.field),
                            issue_text(issue)
                        )),
                );
            }
            if !file.validation.errors.is_empty() || !file.validation.warnings.is_empty() {
                card = card.child(issues);
            }
        }

        card = card.child(self.render_vram_estimate(cx));
        card
    }

    fn render_vram_estimate(&self, _cx: &mut Context<Self>) -> gpui::Div {
        let Some(file) = self.selected_file() else {
            return div();
        };
        let context_len = parse_plain_uint(&file.draft.max_context)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(4096);
        let estimate = basalt_hub::vram::estimate_fit(
            self.context.model_size_bytes,
            context_len,
            self.context.free_vram_mib,
            self.context.available_ram_mib,
        );
        let total_gib = estimate.total_mib as f64 / 1024.0;
        let free_gib = self.context.free_vram_mib as f64 / 1024.0;

        let mut col = div()
            .flex()
            .flex_col()
            .gap(theme::s_4())
            .child(
                theme::type_card_heading(div())
                    .child(rust_i18n::t!("config_studio.vram_title").into_owned()),
            )
            .child(
                theme::type_caption(div())
                    .text_color(theme::text_muted())
                    .child(rust_i18n::t!("config_studio.vram_disclaimer").into_owned()),
            )
            .child(
                theme::type_dense(div()).child(
                    rust_i18n::t!("config_studio.vram_total")
                        .replace("{gib}", &format!("{total_gib:.1}"))
                        .replace(
                            "{weights}",
                            &(estimate.weights_mib as f64 / 1024.0).to_string(),
                        )
                        .replace("{kv}", &(estimate.kv_cache_mib as f64 / 1024.0).to_string())
                        .replace(
                            "{overhead}",
                            &(estimate.overhead_mib as f64 / 1024.0).to_string(),
                        ),
                ),
            )
            .child(theme::type_detail(div()).child(fit_level_label(estimate.fit)));

        if self.context.free_vram_mib > 0 {
            let pct = (estimate.total_mib as f32 / self.context.free_vram_mib as f32 * 100.0)
                .clamp(0.0, 100.0);
            let bar = div()
                .flex()
                .flex_row()
                .w_full()
                .h(theme::s_8())
                .bg(theme::wash())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_4())
                .overflow_hidden()
                .child(div().h_full().flex_grow(pct.max(0.001)).bg(if pct > 90.0 {
                    theme::danger()
                } else {
                    theme::metric_vram()
                }))
                .child(div().h_full().flex_grow((100.0 - pct).max(0.001)));
            col = col.child(bar).child(
                theme::type_caption(div())
                    .text_color(theme::text_muted())
                    .child(
                        rust_i18n::t!("config_studio.vram_pct")
                            .replace("{pct}", &format!("{pct:.0}"))
                            .replace("{free}", &format!("{free_gib:.1}")),
                    ),
            );
        }
        col
    }

    fn render_file_ops_card(&mut self, cx: &mut Context<Self>) -> Card {
        let path_label = self.selected_path_label();
        let mut card = Card::new()
            .heading(rust_i18n::t!("config_studio.file_ops_title").into_owned())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(theme::s_6())
                    .child(
                        Button::new(
                            "cs-ops-copy",
                            rust_i18n::t!("config_studio.copy_path").into_owned(),
                        )
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .disabled(path_label.is_empty())
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                if let Some(path) = this.selected.clone() {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        path.to_string_lossy().into_owned(),
                                    ));
                                    this.notice = Some(
                                        rust_i18n::t!("config_studio.copied_path").into_owned(),
                                    );
                                }
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        Button::new(
                            "cs-ops-open",
                            rust_i18n::t!("config_studio.open_external").into_owned(),
                        )
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .disabled(path_label.is_empty())
                        .on_click(cx.listener(
                            |this, _event, _window, _cx| {
                                if let Some(path) = this.selected.clone() {
                                    open_in_default_editor(path);
                                }
                            },
                        )),
                    )
                    .child(
                        Button::new(
                            "cs-ops-revert",
                            rust_i18n::t!("config_studio.revert_action").into_owned(),
                        )
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .disabled(!self.is_dirty_selected())
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.revert_selected(cx);
                            },
                        )),
                    ),
            );
        if !path_label.is_empty() {
            card = card.child(
                theme::type_mono(div())
                    .text_size(theme::fs_11())
                    .text_color(theme::text_muted())
                    .child(path_label),
            );
        }
        card
    }
}

fn auto_label() -> String {
    rust_i18n::t!("config_editor.auto_value").into_owned()
}

fn off_label() -> String {
    rust_i18n::t!("config_editor.off_value").into_owned()
}

fn fit_level_label(fit: basalt_hub::vram::FitLevel) -> String {
    match fit {
        basalt_hub::vram::FitLevel::FitsVram => {
            rust_i18n::t!("config_studio.fit_fits_vram").into_owned()
        }
        basalt_hub::vram::FitLevel::TightVram => {
            rust_i18n::t!("config_studio.fit_tight_vram").into_owned()
        }
        basalt_hub::vram::FitLevel::OffloadRam => {
            rust_i18n::t!("config_studio.fit_offload_ram").into_owned()
        }
        basalt_hub::vram::FitLevel::ExceedsBoth => {
            rust_i18n::t!("config_studio.fit_exceeds_both").into_owned()
        }
    }
}

/// Translates one validation issue through its literal i18n key.
fn issue_text(issue: &StudioIssue) -> String {
    issue_text_by_key(issue.message_key)
}

/// Resolves a validation message key to its localized text.
fn issue_text_by_key(key: &str) -> String {
    match key {
        "config_studio.err_alias_empty" => {
            rust_i18n::t!("config_studio.err_alias_empty").into_owned()
        }
        "config_studio.err_alias_chars" => {
            rust_i18n::t!("config_studio.err_alias_chars").into_owned()
        }
        "config_studio.err_alias_long" => {
            rust_i18n::t!("config_studio.err_alias_long").into_owned()
        }
        "config_studio.err_positive_int" => {
            rust_i18n::t!("config_studio.err_positive_int").into_owned()
        }
        "config_studio.err_enum" => rust_i18n::t!("config_studio.err_enum").into_owned(),
        "config_studio.err_temperature" => {
            rust_i18n::t!("config_studio.err_temperature").into_owned()
        }
        "config_studio.err_top_p" => rust_i18n::t!("config_studio.err_top_p").into_owned(),
        "config_studio.err_min_p" => rust_i18n::t!("config_studio.err_min_p").into_owned(),
        "config_studio.err_rep_penalty" => {
            rust_i18n::t!("config_studio.err_rep_penalty").into_owned()
        }
        "config_studio.err_non_negative_int" => {
            rust_i18n::t!("config_studio.err_non_negative_int").into_owned()
        }
        "config_studio.err_resident_budget" => {
            rust_i18n::t!("config_studio.err_resident_budget").into_owned()
        }
        "config_studio.warn_max_context" => {
            rust_i18n::t!("config_studio.warn_max_context").into_owned()
        }
        "config_studio.warn_kv_fp16" => rust_i18n::t!("config_studio.warn_kv_fp16").into_owned(),
        "config_studio.warn_mmap_off" => rust_i18n::t!("config_studio.warn_mmap_off").into_owned(),
        _ => String::new(),
    }
}

/// Localized friendly label for one config field key.
fn field_label(field: &str) -> String {
    match field {
        "alias" => rust_i18n::t!("config_studio.alias_label").into_owned(),
        "gpu" => rust_i18n::t!("config_editor.gpu_label").into_owned(),
        "gpu-mode" => rust_i18n::t!("config_studio.gpu_mode_label").into_owned(),
        "kv" => rust_i18n::t!("models.kv_label").into_owned(),
        "drafter" => rust_i18n::t!("models.drafter_label").into_owned(),
        "vision" => rust_i18n::t!("models.vision_label").into_owned(),
        "max-context" => rust_i18n::t!("config_editor.max_ctx_label").into_owned(),
        "prefill" => rust_i18n::t!("config_studio.prefill_label").into_owned(),
        "expert-cache" => rust_i18n::t!("config_editor.expert_cache_label").into_owned(),
        "resident-budget-gib" => rust_i18n::t!("config_studio.resident_budget_label").into_owned(),
        "mmap-experts" => rust_i18n::t!("config_studio.mmap_experts_label").into_owned(),
        "resident-experts" => rust_i18n::t!("config_studio.resident_experts_label").into_owned(),
        "fit-max-tokens" => rust_i18n::t!("config_studio.fit_max_tokens_label").into_owned(),
        "reasoning-effort" => rust_i18n::t!("chat.effort_label").into_owned(),
        "reasoning-budget-tokens" => {
            rust_i18n::t!("config_studio.reasoning_budget_label").into_owned()
        }
        "temperature" => rust_i18n::t!("config_studio.temperature_label").into_owned(),
        "top-p" => rust_i18n::t!("config_studio.top_p_label").into_owned(),
        "top-k" => rust_i18n::t!("config_studio.top_k_label").into_owned(),
        "min-p" => rust_i18n::t!("config_studio.min_p_label").into_owned(),
        "repetition-penalty" => rust_i18n::t!("config_studio.rep_penalty_label").into_owned(),
        other => other.to_owned(),
    }
}

/// Marks which lines of `new` differ from `old` using common prefix/suffix trimming:
/// the changed middle block of the newer text is marked `true`.
#[must_use]
pub(crate) fn changed_line_marks(old: &[String], new: &[String]) -> Vec<bool> {
    let mut start = 0;
    while start < old.len() && start < new.len() && old[start] == new[start] {
        start += 1;
    }
    let mut end_old = old.len();
    let mut end_new = new.len();
    while end_old > start && end_new > start && old[end_old - 1] == new[end_new - 1] {
        end_old -= 1;
        end_new -= 1;
    }
    let mut marks = vec![false; new.len()];
    for mark in marks.iter_mut().take(end_new).skip(start) {
        *mark = true;
    }
    marks
}

impl ConfigStudio {
    #[expect(
        clippy::too_many_lines,
        reason = "single layout builder covering both diff modes"
    )]
    fn render_diff_modal(&mut self, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        let mode = self.diff_mode.unwrap_or(DiffMode::Save);
        let rows: Vec<DiffRow> = match mode {
            DiffMode::Save => match self.selected_file() {
                Some(file) => diff_rows(&file.baseline, &file.draft),
                None => Vec::new(),
            },
            DiffMode::External => match (self.disk_config_for_selected(), self.selected_file()) {
                (Some(disk), Some(file)) => diff_rows(&disk, &file.draft),
                _ => Vec::new(),
            },
        };
        let can_confirm = mode == DiffMode::Save && self.can_save();
        let empty_label = rust_i18n::t!("config_studio.value_empty").into_owned();
        let title = if mode == DiffMode::Save {
            rust_i18n::t!("config_studio.diff_title_save").into_owned()
        } else {
            rust_i18n::t!("config_studio.diff_title_external").into_owned()
        };
        let description = if mode == DiffMode::Save {
            rust_i18n::t!("config_studio.diff_desc_save").into_owned()
        } else {
            rust_i18n::t!("config_studio.diff_desc_external").into_owned()
        };

        let mut body = div()
            .flex()
            .flex_col()
            .gap(theme::s_8())
            .child(theme::type_card_heading(div()).child(title))
            .child(theme::type_detail(div()).child(description));

        if rows.is_empty() {
            body = body.child(
                theme::type_detail(div())
                    .child(rust_i18n::t!("config_studio.diff_no_changes").into_owned()),
            );
        }
        for row in &rows {
            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(theme::s_8())
                    .child(
                        div()
                            .w(theme::s_32() * 4.5 + theme::s_6())
                            .flex_shrink_0()
                            .child(theme::type_detail(div()).child(field_label(&row.field))),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            theme::type_mono(div())
                                .text_size(theme::fs_11())
                                .text_color(theme::danger())
                                .child(if row.old.is_empty() {
                                    empty_label.clone()
                                } else {
                                    row.old.clone()
                                }),
                        ),
                    )
                    .child(theme::type_detail(div()).child("\u{2192}"))
                    .child(
                        div().flex_1().min_w_0().child(
                            theme::type_mono(div())
                                .text_size(theme::fs_11())
                                .text_color(theme::synced())
                                .child(if row.new.is_empty() {
                                    empty_label.clone()
                                } else {
                                    row.new.clone()
                                }),
                        ),
                    ),
            );
        }

        let footer = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .gap(theme::s_6())
            .child(
                Button::new(
                    "cs-diff-cancel",
                    rust_i18n::t!("preset.cancel_action").into_owned(),
                )
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Small)
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.close_diff_modal(cx);
                })),
            );
        if mode == DiffMode::Save {
            let footer = footer.child(
                Button::new(
                    "cs-diff-confirm",
                    rust_i18n::t!("config_studio.diff_confirm").into_owned(),
                )
                .variant(ButtonVariant::Primary)
                .size(ButtonSize::Small)
                .disabled(!can_confirm)
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.confirm_save(cx);
                })),
            );
            body = body.child(footer);
        } else {
            body = body.child(footer);
        }

        let modal = div()
            .id("cs-diff-modal")
            .occlude()
            .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                cx.stop_propagation();
            })
            .flex()
            .flex_col()
            .gap(theme::s_12())
            .w(theme::s_32() * 20.0)
            .max_w(theme::s_32() * 20.0)
            .p(theme::s_16())
            .bg(theme::card())
            .border(theme::border_1())
            .border_color(theme::line_strong())
            .rounded(theme::r_12())
            .shadow(theme::elev_2())
            .overflow_y_scroll()
            .max_h(theme::s_32() * 21.0)
            .child(body);

        deferred(
            div()
                .id("cs-diff-backdrop")
                .occlude()
                .absolute()
                .inset_0()
                .bg(theme::modal_backdrop())
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _event, _window, cx| {
                        this.close_diff_modal(cx);
                    }),
                )
                .child(modal),
        )
        .with_priority(1)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "single layout builder for the new-config modal"
    )]
    fn render_new_modal(&mut self, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        let has_selection = self.selected.is_some();
        let name_empty = self.new_name_input.read(cx).text().trim().is_empty();
        let model_name = if self.context.model_name.is_empty() {
            rust_i18n::t!("config_studio.chain_no_model").into_owned()
        } else {
            self.context.model_name.clone()
        };
        let model_path = self
            .context
            .model_path
            .as_deref()
            .map_or_default(|p| p.display().to_string());

        let mut body = div()
            .flex()
            .flex_col()
            .gap(theme::s_12())
            .child(
                theme::type_card_heading(div())
                    .child(rust_i18n::t!("config_studio.new_title").into_owned()),
            )
            .child(
                theme::type_detail(div())
                    .child(rust_i18n::t!("config_studio.new_desc").into_owned()),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_4())
                    .child(
                        theme::type_detail(div())
                            .child(rust_i18n::t!("config_studio.new_name_label").into_owned()),
                    )
                    .child(self.new_name_input.clone()),
            );

        if has_selection {
            let source_track = segmented_track()
                .child(
                    SegmentOption::new(
                        "cs-new-src-copy",
                        rust_i18n::t!("config_studio.new_source_copy").into_owned(),
                        self.new_source_copy,
                    )
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.new_source_copy = true;
                        cx.notify();
                    })),
                )
                .child(
                    SegmentOption::new(
                        "cs-new-src-blank",
                        rust_i18n::t!("config_studio.new_source_blank").into_owned(),
                        !self.new_source_copy,
                    )
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.new_source_copy = false;
                        cx.notify();
                    })),
                );
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_4())
                    .child(
                        theme::type_detail(div())
                            .child(rust_i18n::t!("config_studio.new_source_label").into_owned()),
                    )
                    .child(source_track),
            );
        } else {
            body = body.child(
                theme::type_caption(div())
                    .text_color(theme::text_muted())
                    .child(rust_i18n::t!("config_studio.new_source_blank_only").into_owned()),
            );
        }

        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap(theme::s_4())
                .child(
                    theme::type_detail(div())
                        .child(rust_i18n::t!("config_studio.new_bound_label").into_owned()),
                )
                .child(theme::type_dense(div()).child(model_name))
                .child(
                    theme::type_mono(div())
                        .text_size(theme::fs_11())
                        .text_color(theme::text_muted())
                        .child(model_path),
                ),
        );

        let footer = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .gap(theme::s_6())
            .child(
                Button::new(
                    "cs-new-cancel",
                    rust_i18n::t!("preset.cancel_action").into_owned(),
                )
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Small)
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.new_modal_open = false;
                    cx.notify();
                })),
            )
            .child(
                Button::new(
                    "cs-new-create",
                    rust_i18n::t!("config_studio.new_create").into_owned(),
                )
                .variant(ButtonVariant::Primary)
                .size(ButtonSize::Small)
                .disabled(name_empty || self.context.model_path.is_none())
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.create_new_config(cx);
                })),
            );
        body = body.child(footer);

        let modal = div()
            .id("cs-new-modal")
            .occlude()
            .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                cx.stop_propagation();
            })
            .flex()
            .flex_col()
            .gap(theme::s_12())
            .w(theme::s_32() * 17.5)
            .max_w(theme::s_32() * 17.5)
            .p(theme::s_16())
            .bg(theme::card())
            .border(theme::border_1())
            .border_color(theme::line_strong())
            .rounded(theme::r_12())
            .shadow(theme::elev_2())
            .child(body);

        deferred(
            div()
                .id("cs-new-backdrop")
                .occlude()
                .absolute()
                .inset_0()
                .bg(theme::modal_backdrop())
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _event, _window, cx| {
                        this.new_modal_open = false;
                        cx.notify();
                    }),
                )
                .child(modal),
        )
        .with_priority(1)
    }
}

impl Render for ConfigStudio {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let width_px: f32 = window.viewport_size().width.into();
        let layout = studio_layout(width_px);

        if self.new_modal_open && self.name_focus_pending {
            self.name_focus_pending = false;
            let name_input = self.new_name_input.clone();
            name_input.update(cx, |input, cx| {
                let handle = input.focus_handle(cx);
                window.focus(&handle, cx);
            });
        }

        let header = Self::render_page_header(cx);

        let entries = build_file_entries(&self.files, &self.context);
        let visible = filter_files_by_query(entries.iter(), &self.search_query);
        let list = self.render_file_list(&visible, &layout, cx);
        let editor = self.render_editor(&layout, cx);
        let work = if layout.stacked {
            div()
                .flex()
                .flex_col()
                .gap(theme::s_16())
                .w_full()
                .min_w_0()
                .child(list)
                .child(editor)
        } else {
            div()
                .flex()
                .flex_row()
                .items_start()
                .gap(theme::s_16())
                .w_full()
                .min_w_0()
                .child(list)
                .child(editor)
        };

        let chain = self.render_chain_card(cx);
        let validation = self.render_validation_card(cx);
        let file_ops = self.render_file_ops_card(cx);
        let bottom = match layout.bottom {
            BottomLayout::ThreeAcross => div()
                .flex()
                .flex_row()
                .items_start()
                .gap(theme::s_16())
                .w_full()
                .min_w_0()
                .child(div().flex_1().min_w_0().child(chain))
                .child(div().flex_1().min_w_0().child(validation))
                .child(div().flex_1().min_w_0().child(file_ops)),
            BottomLayout::ChainFullRow => div()
                .flex()
                .flex_col()
                .gap(theme::s_16())
                .w_full()
                .min_w_0()
                .child(chain)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(theme::s_16())
                        .w_full()
                        .min_w_0()
                        .child(div().flex_1().min_w_0().child(validation))
                        .child(div().flex_1().min_w_0().child(file_ops)),
                ),
            BottomLayout::SingleColumn => div()
                .flex()
                .flex_col()
                .gap(theme::s_16())
                .w_full()
                .min_w_0()
                .child(chain)
                .child(validation)
                .child(file_ops),
        };

        let mut root = div()
            .flex()
            .flex_col()
            .gap(theme::s_16())
            .w_full()
            .min_w_0()
            .child(header)
            .child(work)
            .child(bottom);

        if let Some(notice) = self.notice.clone() {
            root = root.child(
                theme::type_detail(div())
                    .text_color(theme::text_muted())
                    .child(notice),
            );
        }

        if self.diff_mode.is_some() {
            root = root.child(self.render_diff_modal(cx));
        }
        if self.new_modal_open {
            root = root.child(self.render_new_modal(cx));
        }
        root
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> EditableBasaltConfig {
        let mut cfg =
            EditableBasaltConfig::default_for_model(Some(Path::new("C:/Models/Dir/Model.basalt")));
        cfg.alias = "qwen4".to_owned();
        cfg.temperature = "0.6".to_owned();
        cfg.top_p = "0.95".to_owned();
        cfg.min_p = "0.0".to_owned();
        cfg.repetition_penalty = "1.0".to_owned();
        cfg.max_context = "32768".to_owned();
        cfg.prefill = "8192".to_owned();
        cfg
    }

    #[test]
    fn clean_config_has_no_errors() {
        let cfg = sample_config();
        let validation = validate_studio_config(&cfg);
        assert!(validation.is_clean(), "{:?}", validation.errors);
    }

    #[test]
    fn empty_alias_is_an_error() {
        let mut cfg = sample_config();
        cfg.alias = "  ".to_owned();
        let validation = validate_studio_config(&cfg);
        assert_eq!(
            validation.error_for("alias"),
            Some("config_studio.err_alias_empty")
        );
    }

    #[test]
    fn alias_with_quote_or_backslash_is_an_error() {
        let mut cfg = sample_config();
        cfg.alias = "qu\"ote".to_owned();
        assert_eq!(
            validate_studio_config(&cfg).error_for("alias"),
            Some("config_studio.err_alias_chars")
        );
        cfg.alias = "back\\slash".to_owned();
        assert_eq!(
            validate_studio_config(&cfg).error_for("alias"),
            Some("config_studio.err_alias_chars")
        );
    }

    #[test]
    fn oversized_alias_is_an_error() {
        let mut cfg = sample_config();
        cfg.alias = "a".repeat(MAX_ALIAS_LEN + 1);
        assert_eq!(
            validate_studio_config(&cfg).error_for("alias"),
            Some("config_studio.err_alias_long")
        );
    }

    #[test]
    fn sampling_bounds_are_enforced() {
        let mut cfg = sample_config();
        cfg.temperature = "2.5".to_owned();
        assert!(
            validate_studio_config(&cfg)
                .error_for("temperature")
                .is_some()
        );
        cfg.temperature = "-0.1".to_owned();
        assert!(
            validate_studio_config(&cfg)
                .error_for("temperature")
                .is_some()
        );
        cfg.temperature = "2.0".to_owned();
        assert!(
            validate_studio_config(&cfg)
                .error_for("temperature")
                .is_none()
        );

        cfg.top_p = "0.0".to_owned();
        assert!(validate_studio_config(&cfg).error_for("top-p").is_some());
        cfg.top_p = "1.0001".to_owned();
        assert!(validate_studio_config(&cfg).error_for("top-p").is_some());
        cfg.top_p = "1.0".to_owned();
        assert!(validate_studio_config(&cfg).error_for("top-p").is_none());

        cfg.min_p = "1.5".to_owned();
        assert!(validate_studio_config(&cfg).error_for("min-p").is_some());
        cfg.min_p = "0.0".to_owned();
        assert!(validate_studio_config(&cfg).error_for("min-p").is_none());

        cfg.repetition_penalty = "2.0".to_owned();
        assert!(
            validate_studio_config(&cfg)
                .error_for("repetition-penalty")
                .is_none()
        );
        cfg.repetition_penalty = "0.0".to_owned();
        assert!(
            validate_studio_config(&cfg)
                .error_for("repetition-penalty")
                .is_some()
        );
        cfg.repetition_penalty = "2.5".to_owned();
        assert!(
            validate_studio_config(&cfg)
                .error_for("repetition-penalty")
                .is_some()
        );
    }

    #[test]
    fn empty_required_sampling_field_is_an_error() {
        let mut cfg = sample_config();
        cfg.temperature = String::new();
        assert!(
            validate_studio_config(&cfg)
                .error_for("temperature")
                .is_some()
        );
    }

    #[test]
    fn optional_int_fields_must_be_plain_when_set() {
        let mut cfg = sample_config();
        cfg.max_context = "32k".to_owned();
        assert!(
            validate_studio_config(&cfg)
                .error_for("max-context")
                .is_some()
        );
        cfg.max_context = "0".to_owned();
        assert!(
            validate_studio_config(&cfg)
                .error_for("max-context")
                .is_some()
        );
        cfg.max_context = String::new();
        assert!(
            validate_studio_config(&cfg)
                .error_for("max-context")
                .is_none()
        );

        cfg.top_k = "20".to_owned();
        assert!(validate_studio_config(&cfg).error_for("top-k").is_none());
        cfg.top_k = "0".to_owned();
        assert!(validate_studio_config(&cfg).error_for("top-k").is_some());
        cfg.top_k = String::new();
        assert!(validate_studio_config(&cfg).error_for("top-k").is_none());

        cfg.reasoning_budget_tokens = "-5".to_owned();
        assert!(
            validate_studio_config(&cfg)
                .error_for("reasoning-budget-tokens")
                .is_some()
        );
        cfg.reasoning_budget_tokens = "0".to_owned();
        assert!(
            validate_studio_config(&cfg)
                .error_for("reasoning-budget-tokens")
                .is_none()
        );
    }

    #[test]
    fn enum_fields_reject_unknown_values() {
        let mut cfg = sample_config();
        cfg.kv = "int4".to_owned();
        assert!(validate_studio_config(&cfg).error_for("kv").is_some());
        cfg.kv = "FP8".to_owned();
        assert!(validate_studio_config(&cfg).error_for("kv").is_none());
        cfg.vision = "gpu".to_owned();
        assert!(validate_studio_config(&cfg).error_for("vision").is_some());
    }

    #[test]
    fn resident_budget_accepts_auto_and_non_negative() {
        let mut cfg = sample_config();
        cfg.resident_budget_gib = "auto".to_owned();
        assert!(
            validate_studio_config(&cfg)
                .error_for("resident-budget-gib")
                .is_none()
        );
        cfg.resident_budget_gib = "8".to_owned();
        assert!(
            validate_studio_config(&cfg)
                .error_for("resident-budget-gib")
                .is_none()
        );
        cfg.resident_budget_gib = "-2".to_owned();
        assert!(
            validate_studio_config(&cfg)
                .error_for("resident-budget-gib")
                .is_some()
        );
    }

    #[test]
    fn warnings_fire_for_large_context_fp16_and_mmap_off() {
        let mut cfg = sample_config();
        cfg.max_context = "65536".to_owned();
        cfg.kv = "fp16".to_owned();
        cfg.mmap_experts = Some(false);
        let validation = validate_studio_config(&cfg);
        assert!(validation.warnings.iter().any(|w| w.field == "max-context"));
        assert!(validation.warnings.iter().any(|w| w.field == "kv"));
        assert!(
            validation
                .warnings
                .iter()
                .any(|w| w.field == "mmap-experts")
        );
        assert!(validation.is_clean());
    }

    #[test]
    fn diff_rows_only_cover_changed_fields() {
        let baseline = sample_config();
        let mut draft = baseline.clone();
        draft.temperature = "0.7".to_owned();
        draft.alias = "qwen4-fast".to_owned();
        let rows = diff_rows(&baseline, &draft);
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .any(|r| r.field == "temperature" && r.old == "0.6" && r.new == "0.7")
        );
        assert!(rows.iter().any(|r| r.field == "alias"));
    }

    #[test]
    fn changed_field_keys_respect_display_order() {
        let baseline = sample_config();
        let mut draft = baseline.clone();
        draft.top_p = "0.9".to_owned();
        draft.alias = "other".to_owned();
        let keys = changed_field_keys(&baseline, &draft);
        let alias_ix = keys.iter().position(|k| k == "alias").unwrap();
        let top_p_ix = keys.iter().position(|k| k == "top-p").unwrap();
        assert!(alias_ix < top_p_ix);
    }

    #[test]
    fn config_model_path_extracts_first_model() {
        let raw = r#"{"version":2,"models":[{"model":"C:/Models/A.basalt","alias":"a"}]}"#;
        assert_eq!(
            config_model_path(raw),
            Some(PathBuf::from("C:/Models/A.basalt"))
        );
        assert_eq!(config_model_path("{}"), None);
        assert_eq!(config_model_path(r#"{"models":[]}"#), None);
        assert_eq!(config_model_path(r#"{"models":[{"model":"  "}]}"#), None);
    }

    #[test]
    fn filter_owned_configs_is_case_insensitive() {
        let entries = [
            (
                PathBuf::from("c:/models/dir/a.config.json"),
                Some(PathBuf::from("C:\\Models\\Dir\\Model.basalt")),
            ),
            (
                PathBuf::from("c:/models/dir/b.config.json"),
                Some(PathBuf::from("C:\\Models\\Other\\Model.basalt")),
            ),
            (PathBuf::from("c:/models/dir/c.config.json"), None),
        ];
        let owned = filter_owned_configs(Path::new("c:/MODELS/dir/model.basalt"), entries);
        assert_eq!(owned, vec![PathBuf::from("c:/models/dir/a.config.json")]);
    }

    #[test]
    fn file_name_build_sanitizes_and_dedupes() {
        let taken: BTreeSet<String> = [
            "Dir__fast.config.json".to_owned(),
            "Dir__fast-2.config.json".to_owned(),
        ]
        .into_iter()
        .collect();
        // "fast!" sanitizes to "fast_", which is not taken yet.
        assert_eq!(
            build_config_file_name(
                Some(Path::new("C:/Models/Dir/Model.basalt")),
                "fast!",
                &taken
            ),
            "Dir__fast_.config.json"
        );
        let taken3: BTreeSet<String> = [
            "Dir__fast.config.json".to_owned(),
            "Dir__fast-2.config.json".to_owned(),
            "Dir__fast-3.config.json".to_owned(),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            build_config_file_name(
                Some(Path::new("C:/Models/Dir/Model.basalt")),
                "fast",
                &taken3
            ),
            "Dir__fast-4.config.json"
        );
        assert_eq!(
            build_config_file_name(Some(Path::new("C:/Models/Dir/Model.basalt")), "", &taken),
            "Dir__basalt.config.json"
        );
        assert_eq!(
            build_config_file_name(None, "my name", &BTreeSet::new()),
            "my_name.config.json"
        );
    }

    #[test]
    fn friendly_title_strips_prefix_and_suffix() {
        assert_eq!(friendly_title("Dir__code-first.config.json"), "code-first");
        assert_eq!(friendly_title("plain_name.config.json"), "plain name");
        assert_eq!(friendly_title("__weird.config.json"), "weird");
        assert_eq!(friendly_title("only___.config.json"), "only");
    }

    #[test]
    fn external_change_requires_unacked_diff() {
        assert!(external_change_visible("disk2", "base", None));
        assert!(!external_change_visible("base", "base", None));
        assert!(!external_change_visible("disk2", "base", Some("disk2")));
        assert!(external_change_visible("disk3", "base", Some("disk2")));
    }

    #[test]
    fn layout_breakpoints_match_spec() {
        let wide = studio_layout(1400.0);
        assert!(!wide.stacked);
        assert!(!wide.editor_stacked);
        assert_eq!(wide.list_width, 248.0);
        assert_eq!(wide.bottom, BottomLayout::ThreeAcross);

        let medium = studio_layout(1000.0);
        assert!(!medium.stacked);
        assert!(!medium.editor_stacked);
        assert_eq!(medium.list_width, 248.0);
        assert_eq!(medium.bottom, BottomLayout::ChainFullRow);

        let narrow = studio_layout(800.0);
        assert!(narrow.stacked);
        assert!(narrow.editor_stacked);
        assert_eq!(narrow.list_width, 220.0);
        assert_eq!(narrow.bottom, BottomLayout::SingleColumn);

        assert!(studio_layout(900.0).stacked);
        assert!(!studio_layout(901.0).stacked);
        assert!(studio_layout(900.0).editor_stacked);
        assert!(!studio_layout(901.0).editor_stacked);
        assert_eq!(studio_layout(1120.0).bottom, BottomLayout::ChainFullRow);
        assert_eq!(studio_layout(1121.0).bottom, BottomLayout::ThreeAcross);
    }

    #[test]
    fn search_filter_matches_title_and_filename() {
        let entries = [
            ConfigFileEntry {
                path: PathBuf::from("a.config.json"),
                file_name: "Dir__fast.config.json".to_owned(),
                title: "fast".to_owned(),
                is_new: false,
                dirty: false,
                external_changed: false,
                has_errors: false,
                is_effective: false,
                is_default_preset: false,
            },
            ConfigFileEntry {
                path: PathBuf::from("b.config.json"),
                file_name: "Dir__SLOW.config.json".to_owned(),
                title: "SLOW".to_owned(),
                is_new: false,
                dirty: false,
                external_changed: false,
                has_errors: false,
                is_effective: false,
                is_default_preset: false,
            },
        ];
        assert_eq!(filter_files_by_query(entries.iter(), "fa").len(), 1);
        assert_eq!(filter_files_by_query(entries.iter(), "slow").len(), 1);
        assert_eq!(filter_files_by_query(entries.iter(), "").len(), 2);
        assert_eq!(filter_files_by_query(entries.iter(), "zzz").len(), 0);
    }

    #[test]
    fn changed_line_marks_highlights_only_the_middle() {
        let old: Vec<String> = ["a", "b", "c", "d"]
            .iter()
            .map(ToString::to_string)
            .collect();
        let mid: Vec<String> = ["a", "B", "c", "d"]
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            changed_line_marks(&old, &mid),
            vec![false, true, false, false]
        );
        let appended: Vec<String> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            changed_line_marks(&old, &appended),
            vec![false, false, false, false, true]
        );
        assert_eq!(changed_line_marks(&old, &old), vec![false; 4]);
        assert_eq!(changed_line_marks(&[], &["x".to_owned()]), vec![true]);
    }

    #[test]
    fn file_entries_carry_badges_from_context() {
        let path = PathBuf::from("c:/configs/Dir__fast.config.json");
        let mut files = BTreeMap::new();
        let draft = sample_config();
        files.insert(path.clone(), StudioFile::new_draft(draft));
        let context = StudioContext {
            page_active: true,
            model_path: Some(PathBuf::from("C:/Models/Dir/Model.basalt")),
            model_name: "Model".to_owned(),
            model_size_bytes: 0,
            presets: PresetSummary {
                count: 1,
                names: vec!["fast".to_owned()],
                default_name: Some("fast".to_owned()),
                default_config_path: Some(path.clone()),
            },
            effective_config_path: Some(path),
            configs_dir: Some(PathBuf::from("c:/configs")),
            free_vram_mib: 0,
            available_ram_mib: 0,
        };
        let entries = build_file_entries(&files, &context);
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert!(entry.is_new);
        assert!(entry.dirty);
        assert!(entry.is_effective);
        assert!(entry.is_default_preset);
        assert_eq!(entry.title, "fast");
    }

    #[test]
    fn parse_helpers_match_js_number_semantics() {
        assert_eq!(parse_loose_float("0.6"), Some(0.6));
        assert_eq!(parse_loose_float(" 1e3 "), Some(1000.0));
        assert_eq!(parse_loose_float(".5"), Some(0.5));
        assert_eq!(parse_loose_float("5."), Some(5.0));
        assert_eq!(parse_loose_float("abc"), None);
        assert_eq!(parse_loose_float("1abc"), None);
        assert_eq!(parse_loose_float(""), None);
        assert_eq!(parse_loose_float("0x10"), None);
        assert_eq!(parse_plain_uint("32768"), Some(32_768));
        assert_eq!(parse_plain_uint("-1"), None);
        assert_eq!(parse_plain_uint("1.5"), None);
        assert_eq!(parse_optional_bool("true"), Some(true));
        assert_eq!(parse_optional_bool("false"), Some(false));
        assert_eq!(parse_optional_bool(""), None);
    }

    #[test]
    fn set_field_value_roundtrips_field_value() {
        let mut cfg = sample_config();
        set_field_value(&mut cfg, "max-context", " 65536 ");
        assert_eq!(field_value(&cfg, "max-context"), "65536");
        set_field_value(&mut cfg, "mmap-experts", "false");
        assert_eq!(cfg.mmap_experts, Some(false));
        assert_eq!(field_value(&cfg, "mmap-experts"), "false");
        set_field_value(&mut cfg, "mmap-experts", "");
        assert_eq!(cfg.mmap_experts, None);
        set_field_value(&mut cfg, "temperature", " 0.7 ");
        assert_eq!(field_value(&cfg, "temperature"), "0.7");
    }
}
