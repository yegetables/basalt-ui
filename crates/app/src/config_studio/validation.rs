//! Field mapping, validation, and diff helpers for the Config Studio form.

use basalt_engines::basalt_config::EditableBasaltConfig;

use crate::api_models::MAX_ALIAS_LEN;

/// Config field keys edited by the studio form, in display order.
const FIELD_KEYS: [&str; 21] = [
    "alias",
    "gpu",
    "gpu-mode",
    "kv",
    "drafter",
    "vision",
    "max-context",
    "kv-pool",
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
    /// i18n key describing the problem (rendered through the i18n helper).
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
pub(crate) fn parse_loose_float(raw: impl AsRef<str>) -> Option<f64> {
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
pub(crate) fn parse_plain_uint(raw: impl AsRef<str>) -> Option<u64> {
    let trimmed = raw.as_ref().trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    trimmed.parse::<u64>().ok()
}

/// Accepts a positive token count as plain digits or digits with a `k`/`m` unit (`32k`, `1M`).
fn is_valid_kv_pool_count(raw: &str) -> bool {
    let trimmed = raw.trim();
    let (digits, multiplier) = if let Some(digits) = trimmed.strip_suffix(['k', 'K']) {
        (digits, 1_000_u128)
    } else if let Some(digits) = trimmed.strip_suffix(['m', 'M']) {
        (digits, 1_000_000_u128)
    } else {
        (trimmed, 1_u128)
    };
    !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && digits
            .parse::<u128>()
            .is_ok_and(|n| n.saturating_mul(multiplier) > 0)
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

    // kv-pool: empty means the engine default (on); true/on/full and positive token counts are
    // valid. Basalt 0.8 removed off/false, so keep rejecting it explicitly instead of saving it.
    let kv_pool = field_value(cfg, "kv-pool");
    let kv_pool = kv_pool.trim();
    if kv_pool.eq_ignore_ascii_case("false") || kv_pool.eq_ignore_ascii_case("off") {
        errors.push(StudioIssue {
            field: "kv-pool",
            message_key: "config_studio.err_kv_pool_false",
        });
    } else if kv_pool.is_empty()
        || kv_pool.eq_ignore_ascii_case("true")
        || kv_pool.eq_ignore_ascii_case("on")
        || kv_pool.eq_ignore_ascii_case("full")
    {
        if kv_pool.eq_ignore_ascii_case("full")
            && parse_plain_uint(field_value(cfg, "max-context"))
                .is_some_and(|v| v > MAX_CONTEXT_WARN)
        {
            warnings.push(StudioIssue {
                field: "kv-pool",
                message_key: "config_studio.warn_kv_pool_full_context",
            });
        }
    } else if !is_valid_kv_pool_count(kv_pool) {
        errors.push(StudioIssue {
            field: "kv-pool",
            message_key: "config_studio.err_kv_pool_invalid",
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
pub(crate) fn field_value(cfg: &EditableBasaltConfig, key: &str) -> String {
    match key {
        "alias" => cfg.alias.clone(),
        "gpu" => cfg.gpu.clone(),
        "gpu-mode" => cfg.gpu_mode.clone(),
        "kv" => cfg.kv.clone(),
        "drafter" => cfg.drafter.clone(),
        "vision" => cfg.vision.clone(),
        "max-context" => cfg.max_context.clone(),
        "kv-pool" => cfg.kv_pool.clone(),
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
pub(crate) fn set_field_value(cfg: &mut EditableBasaltConfig, key: &str, value: &str) {
    let trimmed = value.trim();
    match key {
        "alias" => trimmed.clone_into(&mut cfg.alias),
        "gpu" => trimmed.clone_into(&mut cfg.gpu),
        "gpu-mode" => trimmed.clone_into(&mut cfg.gpu_mode),
        "kv" => trimmed.clone_into(&mut cfg.kv),
        "drafter" => trimmed.clone_into(&mut cfg.drafter),
        "vision" => trimmed.clone_into(&mut cfg.vision),
        "max-context" => trimmed.clone_into(&mut cfg.max_context),
        "kv-pool" => trimmed.clone_into(&mut cfg.kv_pool),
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

pub(crate) fn parse_optional_bool(raw: &str) -> Option<bool> {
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
