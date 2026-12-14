//! Per-model launch profiles stored under `profile/params/<model_stem>.launch.json`.
//!
//! Profiles carry [`LAUNCH_SCHEMA_VERSION`] and reject unknown fields so typos or files written
//! by a newer version surface cleanly instead of being silently dropped.

use std::path::Path;

/// Version stamped into every [`LaunchProfile`].
pub const LAUNCH_SCHEMA_VERSION: u32 = 1;

/// Smallest accepted `max_context` value, in tokens.
pub const MIN_CONTEXT: u32 = 256;

/// Largest accepted `max_context` value, in tokens.
pub const MAX_CONTEXT: u32 = 4_194_304;

/// Inclusive upper bound on the length of [`LaunchProfile::alias`].
const MAX_ALIAS_LEN: usize = 128;

/// KV-cache quantization requested for a model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KvCacheType {
    /// Let Basalt choose its default KV cache dtype.
    #[default]
    Auto,
    /// IEEE half precision cache.
    Fp16,
    /// Signed 8-bit cache.
    Int8,
    /// NVIDIA 4-bit floating point cache.
    Nvfp4,
    /// 8-bit floating point cache.
    Fp8,
    /// Mixed K8 / V4 cache.
    K8v4,
    /// Mixed K8 / V5 cache.
    K8v5,
}

impl KvCacheType {
    /// Official Basalt wire value for `kv`, or `None` for [`Self::Auto`].
    #[must_use]
    pub const fn as_basalt_value(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::Fp16 => Some("fp16"),
            Self::Int8 => Some("int8"),
            Self::Nvfp4 => Some("nvfp4"),
            Self::Fp8 => Some("fp8"),
            Self::K8v4 => Some("k8v4"),
            Self::K8v5 => Some("k8v5"),
        }
    }
}

/// Speculative decoding drafter requested for a model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DrafterMode {
    /// Let Basalt choose or use the pack default.
    #[default]
    Auto,
    /// Multi-token prediction drafter (`mtp`).
    Mtp,
    /// DFlash 2 block drafter (`dflash2`).
    Dflash2,
    /// Combined MTP + DFlash 2 drafter (`dmtp`).
    Dmtp,
}

impl DrafterMode {
    /// Official Basalt wire value for `drafter`, or `None` for [`Self::Auto`].
    #[must_use]
    pub const fn as_basalt_value(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::Mtp => Some("mtp"),
            Self::Dflash2 => Some("dflash2"),
            Self::Dmtp => Some("dmtp"),
        }
    }
}

/// Vision encoder mode for a multimodal `.basalt` pack.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisionMode {
    /// Vision disabled (text only).
    #[default]
    Off,
    /// Built-in on-demand encoder (`dynamic`, zero VRAM at rest).
    Dynamic,
    /// Sidecar encoder on CPU (`cpu`).
    Cpu,
}

impl VisionMode {
    /// Official Basalt wire value for `vision`, or `None` for [`Self::Off`].
    #[must_use]
    pub const fn as_basalt_value(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Dynamic => Some("dynamic"),
            Self::Cpu => Some("cpu"),
        }
    }
}

/// Persisted per-model launch profile.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchProfile {
    /// Schema version of this file; must equal [`LAUNCH_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Model display/stem identifier.
    pub model_name: String,
    /// Optional alias exposed via the API.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    /// Optional maximum context window override (`MIN_CONTEXT..=MAX_CONTEXT`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_context: Option<u32>,
    /// KV-cache quantization preference.
    #[serde(default)]
    pub kv_cache: KvCacheType,
    /// Speculative decoding drafter preference.
    #[serde(default)]
    pub drafter: DrafterMode,
    /// Multimodal vision preference.
    #[serde(default)]
    pub vision: VisionMode,
    /// Clamp `max_tokens` to remaining context instead of returning HTTP 400.
    #[serde(default)]
    pub fit_max_tokens: bool,
    /// Optional preferred GPU index (`nvidia-smi` order).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_index: Option<u32>,
    /// Extra CLI arguments appended verbatim (never through a shell).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_args: Vec<String>,
}

impl LaunchProfile {
    /// Builds a default launch profile for `model_name`.
    #[must_use]
    pub fn new_for_model(model_name: impl Into<String>) -> Self {
        Self {
            schema_version: LAUNCH_SCHEMA_VERSION,
            model_name: model_name.into(),
            alias: None,
            max_context: None,
            kv_cache: KvCacheType::default(),
            drafter: DrafterMode::default(),
            vision: VisionMode::default(),
            fit_max_tokens: false,
            gpu_index: None,
            extra_args: Vec::new(),
        }
    }

    /// Checks internal consistency and value bounds of this profile.
    pub fn validate(&self) -> Result<(), crate::CoreError> {
        if self.schema_version != LAUNCH_SCHEMA_VERSION {
            return Err(invalid_profile(format!(
                "unsupported launch schema version {} (expected {LAUNCH_SCHEMA_VERSION})",
                self.schema_version
            )));
        }
        if self.model_name.trim().is_empty() {
            return Err(invalid_profile("launch profile has an empty model name"));
        }
        if let Some(ctx) = self.max_context
            && !(MIN_CONTEXT..=MAX_CONTEXT).contains(&ctx)
        {
            return Err(invalid_profile(format!(
                "max_context {ctx} is outside {MIN_CONTEXT}..={MAX_CONTEXT}"
            )));
        }
        if let Some(alias) = &self.alias {
            let trimmed = alias.trim();
            if trimmed.is_empty() {
                return Err(invalid_profile("launch profile alias is blank"));
            }
            if trimmed.chars().count() > MAX_ALIAS_LEN {
                return Err(invalid_profile(format!(
                    "launch profile alias exceeds {MAX_ALIAS_LEN} characters"
                )));
            }
            if let Some(bad) = trimmed.chars().find(|ch| ch.is_control()) {
                return Err(invalid_profile(format!(
                    "launch profile alias contains control character ({bad:?})"
                )));
            }
        }
        Ok(())
    }

    /// Loads a launch profile from `path`, returning [`Self::new_for_model`] if absent.
    pub fn load_from_path(path: &Path, model_name: &str) -> Result<Self, crate::CoreError> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::new_for_model(model_name));
            }
            Err(err) => return Err(crate::CoreError::Io(err)),
        };
        let profile: Self = serde_json::from_slice(&bytes)?;
        profile.validate()?;
        Ok(profile)
    }

    /// Validates and saves this profile as pretty-printed JSON, creating parent dirs if needed.
    pub fn save_to_path(&self, path: &Path) -> Result<(), crate::CoreError> {
        self.validate()?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(self)?;
        std::fs::write(path, bytes)?;
        Ok(())
    }
}

fn invalid_profile(message: impl Into<String>) -> crate::CoreError {
    crate::CoreError::InvalidProfile(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample() -> LaunchProfile {
        LaunchProfile {
            schema_version: LAUNCH_SCHEMA_VERSION,
            model_name: "qwen4-35b-a3b".to_owned(),
            alias: Some("qwen4".to_owned()),
            max_context: Some(131_072),
            kv_cache: KvCacheType::Int8,
            drafter: DrafterMode::Dflash2,
            vision: VisionMode::Dynamic,
            fit_max_tokens: true,
            gpu_index: Some(0),
            extra_args: vec!["--request-lines".to_owned()],
        }
    }

    #[test]
    fn defaults_and_wire_values_match_basalt_schema() {
        let profile = LaunchProfile::new_for_model("qwen4-35b-a3b");
        assert_eq!(profile.schema_version, LAUNCH_SCHEMA_VERSION);
        assert_eq!(profile.kv_cache.as_basalt_value(), None);
        assert_eq!(KvCacheType::Int8.as_basalt_value(), Some("int8"));
        assert_eq!(KvCacheType::Nvfp4.as_basalt_value(), Some("nvfp4"));
        assert_eq!(DrafterMode::Mtp.as_basalt_value(), Some("mtp"));
        assert_eq!(DrafterMode::Dmtp.as_basalt_value(), Some("dmtp"));
        assert_eq!(VisionMode::Off.as_basalt_value(), None);
        assert_eq!(VisionMode::Dynamic.as_basalt_value(), Some("dynamic"));
        assert!(profile.validate().is_ok());
    }

    #[test]
    fn unknown_field_is_rejected() {
        let raw = r#"{"schema_version":1,"model_name":"x","threads":8}"#;
        assert!(serde_json::from_str::<LaunchProfile>(raw).is_err());
    }

    #[test]
    fn schema_version_context_and_alias_bounds_are_enforced() {
        let mut p = sample();
        p.schema_version = 2;
        assert!(p.validate().is_err());

        let mut p = sample();
        p.max_context = Some(MIN_CONTEXT - 1);
        assert!(p.validate().is_err());
        p.max_context = Some(MAX_CONTEXT + 1);
        assert!(p.validate().is_err());

        let mut p = sample();
        p.alias = Some("bad\nline".to_owned());
        assert!(p.validate().is_err());
    }

    #[test]
    fn save_then_load_roundtrips_and_missing_returns_default() {
        let dir = TempDir::new().expect("tempdir");
        let missing = dir.path().join("absent.launch.json");
        assert_eq!(
            LaunchProfile::load_from_path(&missing, "demo").expect("default"),
            LaunchProfile::new_for_model("demo")
        );

        let path = dir.path().join("params").join("qwen4.launch.json");
        let profile = sample();
        profile.save_to_path(&path).expect("save");
        let loaded = LaunchProfile::load_from_path(&path, "qwen4-35b-a3b").expect("load");
        assert_eq!(loaded, profile);
    }
}
