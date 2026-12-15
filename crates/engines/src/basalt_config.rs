//! Generation of the official `jesdga95/basalt` `basalt_config.json` (version 2).
//!
//! Official Basalt enforces `additionalProperties: false` with kebab-case keys, so optional fields
//! are omitted rather than emitted as `null`.

use std::path::Path;

use basalt_core::launch::LaunchProfile;
use serde::Serialize;

/// Current `basalt_config.json` schema version understood by Basalt.
pub const BASALT_CONFIG_VERSION: u32 = 2;

/// HTTP status returned by `GET /health` while weights are still loading.
pub const HEALTH_LOADING_STATUS: u16 = 503;

/// Default loopback bind address for the managed Basalt server.
pub const DEFAULT_HOST: &str = "127.0.0.1";

/// The `server` block of `basalt_config.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct ServerBlock {
    /// Loopback bind address.
    pub host: String,
    /// TCP port.
    pub port: u16,
    /// HTTP status answered by `/health` while loading (`503`).
    pub health_loading: u16,
}

/// One entry in the `models` array of `basalt_config.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct ModelEntry {
    /// Path to the `.basalt` pack file.
    pub model: String,
    /// Optional model alias exposed by the API.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    /// Optional GPU index (`nvidia-smi` numbering).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu: Option<u32>,
    /// Optional KV-cache wire value (`fp16`, `int8`, `nvfp4`, `fp8`, `k8v4`, `k8v5`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kv: Option<String>,
    /// Optional maximum context window override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_context: Option<u32>,
    /// Optional vision encoder setting (`dynamic`, `cpu`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vision: Option<String>,
    /// Optional speculative drafter (`mtp`, `dflash2`, `dmtp`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drafter: Option<String>,
    /// Clamp `max_tokens` to remaining context instead of HTTP 400.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fit_max_tokens: Option<bool>,
}

/// Complete `basalt_config.json` v2 document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BasaltConfigV2 {
    /// Schema version (`2`).
    pub version: u32,
    /// Server configuration block.
    pub server: ServerBlock,
    /// Model entries (single model in v0.1).
    pub models: Vec<ModelEntry>,
}

/// Builds a schema-compliant [`BasaltConfigV2`] for `model_path` and `profile` on `port`.
#[must_use]
pub fn build_basalt_config(
    model_path: &Path,
    profile: &LaunchProfile,
    port: u16,
) -> BasaltConfigV2 {
    BasaltConfigV2 {
        version: BASALT_CONFIG_VERSION,
        server: ServerBlock {
            host: DEFAULT_HOST.to_owned(),
            port,
            health_loading: HEALTH_LOADING_STATUS,
        },
        models: vec![ModelEntry {
            model: model_path.to_string_lossy().into_owned(),
            alias: profile.alias.clone(),
            gpu: profile.gpu_index,
            kv: profile.kv_cache.as_basalt_value().map(str::to_owned),
            max_context: profile.max_context,
            vision: profile.vision.as_basalt_value().map(str::to_owned),
            drafter: profile.drafter.as_basalt_value().map(str::to_owned),
            fit_max_tokens: profile.fit_max_tokens.then_some(true),
        }],
    }
}

/// Serializes `cfg` as pretty-printed JSON and writes it to `path`.
pub fn write_basalt_config(path: &Path, cfg: &BasaltConfigV2) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(cfg)?;
    std::fs::write(path, bytes)
}

/// Lossless editor model for an arbitrary Basalt v2 JSON config file.
///
/// Preserves every unknown or advanced field in the underlying [`serde_json::Value`] while
/// exposing common `engine` and `models[0]` knobs as typed form fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditableBasaltConfig {
    /// Underlying JSON tree preserved verbatim across saves.
    root: serde_json::Value,
    /// Optional model alias (`models[0].alias`).
    pub alias: String,
    /// Optional GPU index or list string (`models[0].gpu`).
    pub gpu: String,
    /// Optional multi-GPU mode (`models[0].gpu-mode`: `peer`, `split`, `tensor`, `pool`).
    pub gpu_mode: String,
    /// Optional maximum context length (`engine.max-context` or `models[0].max-context`).
    pub max_context: String,
    /// Optional KV pool mode (`engine.kv-pool` or `models[0].kv-pool`: `true`/`on`, `full`,
    /// or a token count like `32k`, `1M`, `300000`; empty = engine default `true`).
    pub kv_pool: String,
    /// Optional prefill chunk size (`engine.prefill`).
    pub prefill: String,
    /// Optional KV-cache dtype (`models[0].kv`: `fp16`, `int8`, `fp8`, `nvfp4`, `k8v4`, `k8v5`).
    pub kv: String,
    /// Optional speculative drafter (`models[0].drafter`: `mtp`, `dflash2`, `dmtp`).
    pub drafter: String,
    /// Optional vision encoder (`models[0].vision`: `dynamic`, `cpu`).
    pub vision: String,
    /// Optional expert cache setting (`engine.expert-cache`, e.g. `auto` or GiB/slots).
    pub expert_cache: String,
    /// Optional RAM budget in GiB for resident experts (`engine.resident-budget-gib`).
    pub resident_budget_gib: String,
    /// Optional `engine.mmap-experts` toggle.
    pub mmap_experts: Option<bool>,
    /// Optional `engine.resident-experts` toggle.
    pub resident_experts: Option<bool>,
    /// Optional `models[0].fit-max-tokens` toggle.
    pub fit_max_tokens: Option<bool>,
    /// Optional default reasoning effort (`models[0].reasoning-effort`).
    pub reasoning_effort: String,
    /// Optional default thinking budget in tokens (`models[0].reasoning-budget-tokens`).
    pub reasoning_budget_tokens: String,
    /// Optional default sampling temperature (`models[0].temperature`).
    pub temperature: String,
    /// Optional default top-p (`models[0].top-p`).
    pub top_p: String,
    /// Optional default top-k (`models[0].top-k`).
    pub top_k: String,
    /// Optional default min-p (`models[0].min-p`).
    pub min_p: String,
    /// Optional default repetition penalty (`models[0].repetition-penalty`).
    pub repetition_penalty: String,
}

impl EditableBasaltConfig {
    /// Creates a clean v2 starter config, optionally referencing `model_path`.
    #[must_use]
    pub fn default_for_model(model_path: Option<&Path>) -> Self {
        let mut model_obj = serde_json::Map::new();
        if let Some(path) = model_path {
            model_obj.insert(
                "model".to_owned(),
                serde_json::Value::String(path.to_string_lossy().into_owned()),
            );
        }
        let root = serde_json::json!({
            "version": BASALT_CONFIG_VERSION,
            "engine": {
                "expert-cache": "auto",
                "mmap-experts": true,
                "resident-experts": false
            },
            "models": [serde_json::Value::Object(model_obj)]
        });
        Self::from_value(root)
    }

    /// Parses a JSON config string into an [`EditableBasaltConfig`].
    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let value: serde_json::Value =
            serde_json::from_str(raw).map_err(|err| format!("invalid JSON: {err}"))?;
        if !value.is_object() {
            return Err("config root must be a JSON object".to_owned());
        }
        Ok(Self::from_value(value))
    }

    /// Loads an [`EditableBasaltConfig`] from `path`.
    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
        Self::from_json_str(&raw)
    }

    fn from_value(root: serde_json::Value) -> Self {
        let engine = root.get("engine").and_then(serde_json::Value::as_object);
        let first_model = root
            .get("models")
            .and_then(serde_json::Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(serde_json::Value::as_object);

        let value_to_string = |v: &serde_json::Value| -> String {
            match v {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Number(n) => n.to_string(),
                serde_json::Value::Bool(b) => b.to_string(),
                _ => String::new(),
            }
        };

        let read_model = |key: &str| -> String {
            first_model
                .and_then(|m| m.get(key))
                .map_or_default(value_to_string)
        };
        let read_engine = |key: &str| -> String {
            engine
                .and_then(|e| e.get(key))
                .map_or_default(value_to_string)
        };

        let max_context = {
            let from_model = read_model("max-context");
            if from_model.is_empty() {
                read_engine("max-context")
            } else {
                from_model
            }
        };
        let kv_pool = {
            let from_model = read_model("kv-pool");
            if from_model.is_empty() {
                read_engine("kv-pool")
            } else {
                from_model
            }
        };

        Self {
            alias: read_model("alias"),
            gpu: read_model("gpu"),
            gpu_mode: read_model("gpu-mode"),
            max_context,
            kv_pool,
            prefill: read_engine("prefill"),
            kv: read_model("kv"),
            drafter: read_model("drafter"),
            vision: read_model("vision"),
            expert_cache: read_engine("expert-cache"),
            resident_budget_gib: read_engine("resident-budget-gib"),
            mmap_experts: engine
                .and_then(|e| e.get("mmap-experts"))
                .and_then(serde_json::Value::as_bool),
            resident_experts: engine
                .and_then(|e| e.get("resident-experts"))
                .and_then(serde_json::Value::as_bool),
            fit_max_tokens: first_model
                .and_then(|m| m.get("fit-max-tokens"))
                .and_then(serde_json::Value::as_bool),
            reasoning_effort: read_model("reasoning-effort"),
            reasoning_budget_tokens: read_model("reasoning-budget-tokens"),
            temperature: read_model("temperature"),
            top_p: read_model("top-p"),
            top_k: read_model("top-k"),
            min_p: read_model("min-p"),
            repetition_penalty: read_model("repetition-penalty"),
            root,
        }
    }

    /// Merges the structured fields back into the preserved JSON tree and serializes as pretty JSON.
    #[must_use]
    pub fn to_pretty_json(&self) -> String {
        let merged = self.merged_value();
        serde_json::to_string_pretty(&merged).unwrap_or_else(|_| "{}".to_owned())
    }

    /// Saves the merged JSON tree to `path`, creating parent directories when needed.
    pub fn save_to_path(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("failed to create {}: {err}", parent.display()))?;
        }
        let text = self.to_pretty_json();
        std::fs::write(path, text)
            .map_err(|err| format!("failed to write {}: {err}", path.display()))
    }

    /// Sets or inserts `models[0].model` to `model_path`, preserving all other fields.
    pub fn set_model_path(&mut self, model_path: &Path) {
        let model_str = model_path.to_string_lossy().into_owned();
        if let Some(root_obj) = self.root.as_object_mut() {
            if !root_obj.contains_key("version") {
                root_obj.insert(
                    "version".to_owned(),
                    serde_json::Value::Number(BASALT_CONFIG_VERSION.into()),
                );
            }
            let models_val = root_obj
                .entry("models".to_owned())
                .or_insert_with(|| serde_json::Value::Array(Vec::new()));
            if let Some(arr) = models_val.as_array_mut() {
                if arr.is_empty() {
                    arr.push(serde_json::Value::Object(serde_json::Map::new()));
                }
                if let Some(first) = arr[0].as_object_mut() {
                    first.insert("model".to_owned(), serde_json::Value::String(model_str));
                }
            }
        }
    }

    /// Merges Basalt CLI arguments into this config JSON, returning any flags that must remain on
    /// the command line (such as `--api-key`, `--totals-reset`, or unknown experimental flags).
    pub fn merge_cli_args(&mut self, raw_args: &str) -> Result<Vec<String>, String> {
        let tokens = crate::raw_args::split_raw_args(raw_args).map_err(|err| err.to_string())?;
        let mut root = self.merged_value();
        let remaining = merge_tokens_into_value(&mut root, &tokens);
        *self = Self::from_value(root);
        Ok(remaining)
    }

    fn merged_value(&self) -> serde_json::Value {
        let mut root = self.root.clone();
        let Some(root_obj) = root.as_object_mut() else {
            return root;
        };

        let model_has_max_context = root_obj
            .get("models")
            .and_then(serde_json::Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(serde_json::Value::as_object)
            .is_some_and(|m| m.contains_key("max-context"));

        // Ensure `engine` block exists when any engine field is populated.
        let has_engine_fields = !self.expert_cache.trim().is_empty()
            || !self.max_context.trim().is_empty()
            || !self.kv_pool.trim().is_empty()
            || !self.prefill.trim().is_empty()
            || !self.resident_budget_gib.trim().is_empty()
            || self.mmap_experts.is_some()
            || self.resident_experts.is_some();
        if has_engine_fields || root_obj.contains_key("engine") {
            let engine_val = root_obj
                .entry("engine".to_owned())
                .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
            if let Some(engine_obj) = engine_val.as_object_mut() {
                set_optional_string(engine_obj, "expert-cache", &self.expert_cache);
                set_optional_number(engine_obj, "prefill", &self.prefill);
                set_optional_number(engine_obj, "resident-budget-gib", &self.resident_budget_gib);
                set_optional_bool(engine_obj, "mmap-experts", self.mmap_experts);
                set_optional_bool(engine_obj, "resident-experts", self.resident_experts);
                if engine_obj.contains_key("max-context") || !model_has_max_context {
                    set_optional_number(engine_obj, "max-context", &self.max_context);
                }
                set_optional_kv_pool(engine_obj, "kv-pool", &self.kv_pool);
            }
        }

        // Update `models[0]` when present or when any model-level knob is populated.
        let has_model_fields = !self.alias.trim().is_empty()
            || !self.gpu.trim().is_empty()
            || !self.gpu_mode.trim().is_empty()
            || !self.kv.trim().is_empty()
            || !self.drafter.trim().is_empty()
            || !self.vision.trim().is_empty()
            || self.fit_max_tokens.is_some()
            || !self.reasoning_effort.trim().is_empty()
            || !self.reasoning_budget_tokens.trim().is_empty()
            || !self.temperature.trim().is_empty()
            || !self.top_p.trim().is_empty()
            || !self.top_k.trim().is_empty()
            || !self.min_p.trim().is_empty()
            || !self.repetition_penalty.trim().is_empty();
        if has_model_fields || root_obj.contains_key("models") {
            let models_val = root_obj
                .entry("models".to_owned())
                .or_insert_with(|| serde_json::Value::Array(Vec::new()));
            if let Some(models_arr) = models_val.as_array_mut() {
                if models_arr.is_empty() {
                    models_arr.push(serde_json::Value::Object(serde_json::Map::new()));
                }
                if let Some(model_obj) = models_arr[0].as_object_mut() {
                    set_optional_string(model_obj, "alias", &self.alias);
                    set_optional_string(model_obj, "gpu", &self.gpu);
                    set_optional_string(model_obj, "gpu-mode", &self.gpu_mode);
                    set_optional_string(model_obj, "kv", &self.kv);
                    set_optional_string(model_obj, "drafter", &self.drafter);
                    set_optional_string(model_obj, "vision", &self.vision);
                    set_optional_bool(model_obj, "fit-max-tokens", self.fit_max_tokens);
                    set_optional_string(model_obj, "reasoning-effort", &self.reasoning_effort);
                    set_optional_number(
                        model_obj,
                        "reasoning-budget-tokens",
                        &self.reasoning_budget_tokens,
                    );
                    set_optional_number(model_obj, "temperature", &self.temperature);
                    set_optional_number(model_obj, "top-p", &self.top_p);
                    set_optional_number(model_obj, "top-k", &self.top_k);
                    set_optional_number(model_obj, "min-p", &self.min_p);
                    set_optional_number(model_obj, "repetition-penalty", &self.repetition_penalty);
                    if model_obj.contains_key("max-context") {
                        set_optional_number(model_obj, "max-context", &self.max_context);
                    }
                    if model_obj.contains_key("kv-pool") {
                        set_optional_kv_pool(model_obj, "kv-pool", &self.kv_pool);
                    }
                }
            }
        }

        root
    }
}

fn set_optional_string(map: &mut serde_json::Map<String, serde_json::Value>, key: &str, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        map.remove(key);
    } else {
        map.insert(
            key.to_owned(),
            serde_json::Value::String(trimmed.to_owned()),
        );
    }
}

fn set_optional_number(map: &mut serde_json::Map<String, serde_json::Value>, key: &str, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        map.remove(key);
    } else if let Ok(num) = trimmed.parse::<i64>() {
        map.insert(key.to_owned(), serde_json::Value::Number(num.into()));
    } else if let Ok(f) = trimmed.parse::<f64>()
        && let Some(num) = serde_json::Number::from_f64(f)
    {
        map.insert(key.to_owned(), serde_json::Value::Number(num));
    } else {
        map.insert(
            key.to_owned(),
            serde_json::Value::String(trimmed.to_owned()),
        );
    }
}

/// Maps a kv-pool value to its Basalt 0.8 JSON type: `true`/`on` and `false`/`off` become
/// booleans (legacy `false` is kept verbatim so validation can flag it), `full` becomes the
/// string `"full"`, plain digits become an integer, and counts like `32k`/`1M` stay strings.
fn parse_kv_pool_json_value(raw: &str) -> serde_json::Value {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("true") || trimmed.eq_ignore_ascii_case("on") {
        return serde_json::Value::Bool(true);
    }
    if trimmed.eq_ignore_ascii_case("false") || trimmed.eq_ignore_ascii_case("off") {
        return serde_json::Value::Bool(false);
    }
    if trimmed.eq_ignore_ascii_case("full") {
        return serde_json::Value::String("full".to_owned());
    }
    if !trimmed.is_empty()
        && trimmed.bytes().all(|b| b.is_ascii_digit())
        && let Ok(n) = trimmed.parse::<u64>()
    {
        return serde_json::Value::Number(n.into());
    }
    serde_json::Value::String(trimmed.to_owned())
}

fn set_optional_kv_pool(
    map: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    raw: &str,
) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        map.remove(key);
    } else {
        map.insert(key.to_owned(), parse_kv_pool_json_value(trimmed));
    }
}

fn set_optional_bool(
    map: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    val: Option<bool>,
) {
    match val {
        Some(flag) => {
            map.insert(key.to_owned(), serde_json::Value::Bool(flag));
        }
        None => {
            map.remove(key);
        }
    }
}

/// Ensures `config_path` has `models[0].model` set to `selected_model` (when provided) and
/// absorbs any `--model` / `--alias` flags from `manual_args` into the config file so Basalt
/// never rejects the launch with "`--model` and `--alias` do not go with `--config`".
///
/// Returns the remaining `manual_args` string with absorbed `--model` / `--alias` flags removed.
pub fn sync_config_before_launch(
    config_path: &Path,
    selected_model: Option<&Path>,
    manual_args: &str,
) -> Result<String, String> {
    let mut cfg = if config_path.is_file() {
        EditableBasaltConfig::load_from_path(config_path)?
    } else {
        EditableBasaltConfig::default_for_model(selected_model)
    };

    if let Some(model) = selected_model {
        cfg.set_model_path(model);
    }

    let tokens = crate::raw_args::split_raw_args(manual_args).map_err(|err| err.to_string())?;
    let mut kept = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        let tok = &tokens[i];
        if tok == "--model"
            && let Some(val) = tokens.get(i + 1)
        {
            cfg.set_model_path(Path::new(val));
            i += 2;
            continue;
        }
        if let Some(val) = tok.strip_prefix("--model=") {
            cfg.set_model_path(Path::new(val));
            i += 1;
            continue;
        }
        if tok == "--alias"
            && let Some(val) = tokens.get(i + 1)
        {
            cfg.alias.clone_from(val);
            i += 2;
            continue;
        }
        if let Some(val) = tok.strip_prefix("--alias=") {
            val.clone_into(&mut cfg.alias);
            i += 1;
            continue;
        }
        kept.push(tok.clone());
        i += 1;
    }

    cfg.save_to_path(config_path)?;
    Ok(join_cli_tokens(&kept))
}

/// Re-quotes CLI tokens containing whitespace so they roundtrip cleanly through `split_raw_args`.
#[must_use]
pub fn join_cli_tokens(tokens: &[String]) -> String {
    tokens
        .iter()
        .map(|tok| {
            if tok.chars().any(char::is_whitespace) {
                format!("\"{tok}\"")
            } else {
                tok.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Clone, Copy)]
enum ConfigBlock {
    Model,
    Engine,
    Server,
}

#[derive(Clone, Copy)]
enum FlagSpec {
    Value(ConfigBlock, &'static str),
    SwitchTrue(ConfigBlock, &'static str),
    SwitchFalse(ConfigBlock, &'static str),
}

fn classify_cli_flag(flag_name: &str) -> Option<FlagSpec> {
    match flag_name {
        // Model-entry fields
        "model" => Some(FlagSpec::Value(ConfigBlock::Model, "model")),
        "alias" => Some(FlagSpec::Value(ConfigBlock::Model, "alias")),
        "gpu" => Some(FlagSpec::Value(ConfigBlock::Model, "gpu")),
        "gpu-mode" => Some(FlagSpec::Value(ConfigBlock::Model, "gpu-mode")),
        "gpu-share" => Some(FlagSpec::Value(ConfigBlock::Model, "gpu-share")),
        "kv" => Some(FlagSpec::Value(ConfigBlock::Model, "kv")),
        "drafter" => Some(FlagSpec::Value(ConfigBlock::Model, "drafter")),
        "vision" => Some(FlagSpec::Value(ConfigBlock::Model, "vision")),
        "vision-exe" => Some(FlagSpec::Value(ConfigBlock::Model, "vision-exe")),
        "reasoning-effort" => Some(FlagSpec::Value(ConfigBlock::Model, "reasoning-effort")),
        "reasoning-budget-tokens" => Some(FlagSpec::Value(
            ConfigBlock::Model,
            "reasoning-budget-tokens",
        )),
        "thinking-loop-tokens" => Some(FlagSpec::Value(ConfigBlock::Model, "thinking-loop-tokens")),
        "thinking-max-codeblocks" => Some(FlagSpec::Value(
            ConfigBlock::Model,
            "thinking-max-codeblocks",
        )),
        "answer-room" => Some(FlagSpec::Value(ConfigBlock::Model, "answer-room")),
        "temperature" => Some(FlagSpec::Value(ConfigBlock::Model, "temperature")),
        "top-p" => Some(FlagSpec::Value(ConfigBlock::Model, "top-p")),
        "top-k" => Some(FlagSpec::Value(ConfigBlock::Model, "top-k")),
        "min-p" => Some(FlagSpec::Value(ConfigBlock::Model, "min-p")),
        "presence-penalty" => Some(FlagSpec::Value(ConfigBlock::Model, "presence-penalty")),
        "frequency-penalty" => Some(FlagSpec::Value(ConfigBlock::Model, "frequency-penalty")),
        "repetition-penalty" => Some(FlagSpec::Value(ConfigBlock::Model, "repetition-penalty")),
        "penalty-last-n" => Some(FlagSpec::Value(ConfigBlock::Model, "penalty-last-n")),
        "seed" => Some(FlagSpec::Value(ConfigBlock::Model, "seed")),
        "min-free-vram-mib" => Some(FlagSpec::Value(ConfigBlock::Model, "min-free-vram-mib")),
        "idle-unload" => Some(FlagSpec::Value(ConfigBlock::Model, "idle-unload")),
        "idle-sleep" => Some(FlagSpec::Value(ConfigBlock::Model, "idle-sleep")),
        "video-max-tokens" => Some(FlagSpec::Value(ConfigBlock::Model, "video-max-tokens")),
        "fit-max-tokens" => Some(FlagSpec::SwitchTrue(ConfigBlock::Model, "fit-max-tokens")),
        "grammar" => Some(FlagSpec::SwitchTrue(ConfigBlock::Model, "grammar")),
        "no-grammar" => Some(FlagSpec::SwitchFalse(ConfigBlock::Model, "grammar")),
        "media-cache" => Some(FlagSpec::SwitchTrue(ConfigBlock::Model, "media-cache")),

        // Engine-level fields
        "max-context" => Some(FlagSpec::Value(ConfigBlock::Engine, "max-context")),
        "kv-pool" => Some(FlagSpec::Value(ConfigBlock::Engine, "kv-pool")),
        "expert-cache" => Some(FlagSpec::Value(ConfigBlock::Engine, "expert-cache")),
        "prefill" => Some(FlagSpec::Value(ConfigBlock::Engine, "prefill")),
        "resident-budget-gib" => Some(FlagSpec::Value(ConfigBlock::Engine, "resident-budget-gib")),
        "peer-reserve-mib" => Some(FlagSpec::Value(ConfigBlock::Engine, "peer-reserve-mib")),
        "script-filter" => Some(FlagSpec::Value(ConfigBlock::Engine, "script-filter")),
        "mmap-experts" => Some(FlagSpec::SwitchTrue(ConfigBlock::Engine, "mmap-experts")),
        "no-mmap-experts" => Some(FlagSpec::SwitchFalse(ConfigBlock::Engine, "mmap-experts")),
        "resident-experts" => Some(FlagSpec::SwitchTrue(
            ConfigBlock::Engine,
            "resident-experts",
        )),
        "no-resident-experts" => Some(FlagSpec::SwitchFalse(
            ConfigBlock::Engine,
            "resident-experts",
        )),

        // Server-level fields
        "host" => Some(FlagSpec::Value(ConfigBlock::Server, "host")),
        "port" => Some(FlagSpec::Value(ConfigBlock::Server, "port")),
        "max-running" => Some(FlagSpec::Value(ConfigBlock::Server, "max-running")),
        "health-loading" => Some(FlagSpec::Value(ConfigBlock::Server, "health-loading")),
        "max-payload-mib" => Some(FlagSpec::Value(ConfigBlock::Server, "max-payload-mib")),
        "more-samplers" => Some(FlagSpec::Value(ConfigBlock::Server, "more-samplers")),
        "gbnf-grammar" => Some(FlagSpec::Value(ConfigBlock::Server, "gbnf-grammar")),
        "totals-file" => Some(FlagSpec::Value(ConfigBlock::Server, "totals-file")),
        "cost-in" => Some(FlagSpec::Value(ConfigBlock::Server, "cost-in")),
        "cost-out" => Some(FlagSpec::Value(ConfigBlock::Server, "cost-out")),
        "cost-cache-write" => Some(FlagSpec::Value(ConfigBlock::Server, "cost-cache-write")),
        "cost-cache-hit" => Some(FlagSpec::Value(ConfigBlock::Server, "cost-cache-hit")),
        "debug" => Some(FlagSpec::SwitchTrue(ConfigBlock::Server, "debug")),
        "request-lines" => Some(FlagSpec::SwitchTrue(ConfigBlock::Server, "request-lines")),
        "lazy" => Some(FlagSpec::SwitchTrue(ConfigBlock::Server, "lazy")),
        "open" => Some(FlagSpec::SwitchTrue(ConfigBlock::Server, "open")),
        "force-call-on-reopen" => Some(FlagSpec::SwitchTrue(
            ConfigBlock::Server,
            "force-call-on-reopen",
        )),

        _ => None,
    }
}

fn parse_scalar_json_value(key: &str, raw: &str) -> serde_json::Value {
    let trimmed = raw.trim();
    if matches!(key, "model" | "alias" | "gpu" | "host") {
        return serde_json::Value::String(trimmed.to_owned());
    }
    if key == "kv-pool" {
        return parse_kv_pool_json_value(trimmed);
    }
    if trimmed.eq_ignore_ascii_case("true") {
        return serde_json::Value::Bool(true);
    }
    if trimmed.eq_ignore_ascii_case("false") {
        return serde_json::Value::Bool(false);
    }
    if let Ok(n) = trimmed.parse::<i64>() {
        return serde_json::Value::Number(n.into());
    }
    if let Ok(f) = trimmed.parse::<f64>()
        && let Some(num) = serde_json::Number::from_f64(f)
    {
        return serde_json::Value::Number(num);
    }
    serde_json::Value::String(trimmed.to_owned())
}

fn write_config_block_value(
    root: &mut serde_json::Value,
    block: ConfigBlock,
    key: &str,
    value: serde_json::Value,
) {
    let Some(root_obj) = root.as_object_mut() else {
        return;
    };
    if !root_obj.contains_key("version") {
        root_obj.insert(
            "version".to_owned(),
            serde_json::Value::Number(BASALT_CONFIG_VERSION.into()),
        );
    }
    match block {
        ConfigBlock::Model => {
            let arr = root_obj
                .entry("models".to_owned())
                .or_insert_with(|| serde_json::Value::Array(Vec::new()));
            if let Some(models) = arr.as_array_mut() {
                if models.is_empty() {
                    models.push(serde_json::Value::Object(serde_json::Map::new()));
                }
                if let Some(first) = models[0].as_object_mut() {
                    first.insert(key.to_owned(), value);
                }
            }
        }
        ConfigBlock::Engine => {
            let eng = root_obj
                .entry("engine".to_owned())
                .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
            if let Some(map) = eng.as_object_mut() {
                map.insert(key.to_owned(), value);
            }
        }
        ConfigBlock::Server => {
            let srv = root_obj
                .entry("server".to_owned())
                .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
            if let Some(map) = srv.as_object_mut() {
                map.insert(key.to_owned(), value);
            }
        }
    }
}

fn merge_tokens_into_value(root: &mut serde_json::Value, tokens: &[String]) -> Vec<String> {
    let mut remaining = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let tok = &tokens[i];
        if i == 0 && tok == "serve" {
            i += 1;
            continue;
        }
        if let Some(stripped) = tok.strip_prefix("--") {
            let (flag_name, inline_val) = match stripped.split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (stripped, None),
            };
            if let Some(spec) = classify_cli_flag(flag_name) {
                match spec {
                    FlagSpec::SwitchTrue(block, key) => {
                        write_config_block_value(root, block, key, serde_json::Value::Bool(true));
                        i += 1;
                        continue;
                    }
                    FlagSpec::SwitchFalse(block, key) => {
                        write_config_block_value(root, block, key, serde_json::Value::Bool(false));
                        i += 1;
                        continue;
                    }
                    FlagSpec::Value(block, key) => {
                        if let Some(val) = inline_val {
                            let parsed = parse_scalar_json_value(key, val);
                            write_config_block_value(root, block, key, parsed);
                            i += 1;
                            continue;
                        }
                        if let Some(next) = tokens.get(i + 1)
                            && !next.starts_with("--")
                        {
                            let parsed = parse_scalar_json_value(key, next);
                            write_config_block_value(root, block, key, parsed);
                            i += 2;
                            continue;
                        }
                    }
                }
            }
        }
        remaining.push(tok.clone());
        i += 1;
    }
    remaining
}

#[cfg(test)]
mod tests {
    use super::*;
    use basalt_core::launch::{DrafterMode, KvCacheType, LaunchProfile, VisionMode};
    use tempfile::TempDir;

    fn sample_profile() -> LaunchProfile {
        LaunchProfile {
            schema_version: basalt_core::launch::LAUNCH_SCHEMA_VERSION,
            model_name: "qwen4-35b-a3b".to_owned(),
            alias: Some("qwen4".to_owned()),
            max_context: Some(131_072),
            kv_cache: KvCacheType::Int8,
            drafter: DrafterMode::Dflash2,
            vision: VisionMode::Dynamic,
            fit_max_tokens: true,
            gpu_index: Some(0),
            extra_args: Vec::new(),
        }
    }

    #[test]
    fn emits_version_two_and_kebab_case_keys() {
        let cfg = build_basalt_config(Path::new("models/qwen4.basalt"), &sample_profile(), 15555);
        let text = serde_json::to_string(&cfg).expect("serializable");
        assert!(text.contains("\"version\":2"), "got {text}");
        assert!(text.contains("\"health-loading\":503"), "got {text}");
        assert!(text.contains("\"max-context\":131072"), "got {text}");
        assert!(text.contains("\"fit-max-tokens\":true"), "got {text}");
        assert!(!text.contains("health_loading"), "snake_case leak: {text}");
        assert!(!text.contains("max_context"), "snake_case leak: {text}");
        assert!(!text.contains("fit_max_tokens"), "snake_case leak: {text}");
    }

    #[test]
    fn unset_optional_fields_are_omitted() {
        let bare = LaunchProfile::new_for_model("demo");
        let cfg = build_basalt_config(Path::new("models/demo.basalt"), &bare, 15555);
        let json = serde_json::to_value(&cfg).expect("serializable");
        let obj = json["models"][0].as_object().expect("model object");
        for key in [
            "alias",
            "gpu",
            "kv",
            "max-context",
            "vision",
            "drafter",
            "fit-max-tokens",
        ] {
            assert!(!obj.contains_key(key), "unexpected key {key} in {obj:?}");
        }
    }

    #[test]
    fn write_creates_parent_directories() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("run").join("basalt_config.json");
        let cfg = build_basalt_config(Path::new("m.basalt"), &sample_profile(), 15555);
        write_basalt_config(&path, &cfg).expect("write");
        let raw = std::fs::read_to_string(&path).expect("read");
        assert!(raw.contains("\"version\": 2"));
    }

    #[test]
    fn editable_config_preserves_unknown_fields_and_updates_structured_knobs() {
        let raw = r#"{
            "version": 2,
            "engine": {
                "expert-cache": "auto",
                "max-context": 2048,
                "mmap-experts": true,
                "resident-experts": false,
                "custom-engine-flag": "keep-me"
            },
            "models": [
                {
                    "alias": "qwen4",
                    "gpu": "0",
                    "kv": "fp16",
                    "model": "D:\\models\\qwen4.basalt",
                    "temperature": 0.6
                }
            ],
            "server": { "host": "127.0.0.1", "port": 58429 }
        }"#;
        let mut cfg = EditableBasaltConfig::from_json_str(raw).expect("parse");
        assert_eq!(cfg.alias, "qwen4");
        assert_eq!(cfg.max_context, "2048");
        assert_eq!(cfg.kv, "fp16");
        assert_eq!(cfg.mmap_experts, Some(true));
        assert_eq!(cfg.resident_experts, Some(false));

        cfg.max_context = "153600".to_owned();
        cfg.kv = "int8".to_owned();
        cfg.drafter = "dflash2".to_owned();
        cfg.vision = "dynamic".to_owned();
        let saved = cfg.to_pretty_json();
        let reparsed: serde_json::Value = serde_json::from_str(&saved).expect("valid json");
        assert_eq!(reparsed["engine"]["max-context"], 153600);
        assert_eq!(reparsed["engine"]["custom-engine-flag"], "keep-me");
        assert_eq!(reparsed["models"][0]["kv"], "int8");
        assert_eq!(reparsed["models"][0]["drafter"], "dflash2");
        assert_eq!(reparsed["models"][0]["vision"], "dynamic");
        assert_eq!(reparsed["models"][0]["temperature"], 0.6);
        assert_eq!(reparsed["server"]["port"], 58429);
    }

    #[test]
    fn merges_cli_args_into_config_and_syncs_model_before_launch() {
        let dir = TempDir::new().expect("tempdir");
        let cfg_path = dir.path().join("mixed.config.json");
        let model_path = Path::new(r"D:\models\Qwen4\qwen4.basalt");

        let mut cfg = EditableBasaltConfig::default_for_model(None);
        let leftover = cfg
            .merge_cli_args(
                "--max-context 153600 --kv nvfp4 --prefill 8192 --fit-max-tokens --reasoning-budget-tokens 4096 --api-key secret123",
            )
            .expect("merge");
        assert_eq!(leftover, vec!["--api-key", "secret123"]);
        cfg.save_to_path(&cfg_path).expect("save");

        let cleaned = sync_config_before_launch(
            &cfg_path,
            Some(model_path),
            "--alias my-qwen --request-lines",
        )
        .expect("sync");
        assert_eq!(cleaned, "--request-lines");

        let reloaded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg_path).expect("read"))
                .expect("valid json");
        assert_eq!(reloaded["engine"]["max-context"], 153600);
        assert_eq!(reloaded["engine"]["prefill"], 8192);
        assert_eq!(
            reloaded["models"][0]["model"],
            r"D:\models\Qwen4\qwen4.basalt"
        );
        assert_eq!(reloaded["models"][0]["alias"], "my-qwen");
        assert_eq!(reloaded["models"][0]["kv"], "nvfp4");
        assert_eq!(reloaded["models"][0]["fit-max-tokens"], true);
        assert_eq!(reloaded["models"][0]["reasoning-budget-tokens"], 4096);
    }
}
