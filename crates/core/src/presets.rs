//! Per-model launch presets persisted under `profile/presets.json`.
//!
//! Presets are pooled by a model's normalized parent directory (group key) so sibling
//! quantization files in the same folder share named presets, while each individual model file
//! remembers its own default preset binding.

use std::collections::BTreeMap;
use std::path::Path;

/// Schema version stamped into `profile/presets.json`.
pub const PRESETS_SCHEMA_VERSION: u32 = 1;

/// Maximum Unicode scalar length allowed for a preset name.
pub const MAX_PRESET_NAME_LEN: usize = 64;

/// Maximum number of saved presets stored within a single model group.
pub const MAX_PRESETS_PER_GROUP: usize = 64;

/// Normalizes a filesystem path into a case-insensitive, slash-normalized lookup key.
#[must_use]
pub fn normalize_model_key(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let trimmed = if raw.len() > 1 {
        raw.trim_end_matches('/')
    } else {
        raw.as_str()
    };
    trimmed.to_ascii_lowercase()
}

/// Returns the shared preset group key for `model_path` (its normalized parent directory).
#[must_use]
pub fn model_group_key(model_path: &Path) -> String {
    match model_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => normalize_model_key(parent),
        _ => "_root".to_owned(),
    }
}

/// A single named launch parameter preset belonging to a model group.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LaunchPreset {
    /// Human-readable unique name within its model group (case-insensitive unique).
    pub name: String,
    /// Optional path to a Basalt JSON config file (`--config "<path>"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_path: Option<String>,
    /// Extra CLI arguments appended after auto-filled `serve --model "..."`.
    #[serde(default)]
    pub extra_args: String,
}

/// Persisted store of per-group launch presets and per-file default preset bindings.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PresetStore {
    /// Schema version of this file.
    pub schema_version: u32,
    /// Shared preset pool keyed by [`model_group_key`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub groups: BTreeMap<String, Vec<LaunchPreset>>,
    /// Per-model-file remembered default preset name keyed by [`normalize_model_key`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_defaults: BTreeMap<String, String>,
}

impl Default for PresetStore {
    fn default() -> Self {
        Self {
            schema_version: PRESETS_SCHEMA_VERSION,
            groups: BTreeMap::new(),
            model_defaults: BTreeMap::new(),
        }
    }
}

impl PresetStore {
    /// Loads the preset store from `path`, returning [`Self::default`] if the file is absent.
    pub fn load_from_path(path: &Path) -> Result<Self, crate::CoreError> {
        let raw = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(crate::CoreError::Io(err)),
        };
        let store: Self = serde_json::from_str(&raw)?;
        if store.schema_version == 0 || store.schema_version > PRESETS_SCHEMA_VERSION {
            return Err(crate::CoreError::InvalidProfile(format!(
                "unsupported presets schema version {} (expected 1..={PRESETS_SCHEMA_VERSION})",
                store.schema_version
            )));
        }
        Ok(store)
    }

    /// Saves the preset store to `path` as pretty-printed JSON, creating parent directories.
    pub fn save_to_path(&self, path: &Path) -> Result<(), crate::CoreError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(self)?;
        std::fs::write(path, text)?;
        Ok(())
    }

    /// Lists all saved presets in `model_path`'s shared directory group.
    #[must_use]
    pub fn presets_for_model(&self, model_path: &Path) -> &[LaunchPreset] {
        let group = model_group_key(model_path);
        self.groups.get(&group).map_or(&[], Vec::as_slice)
    }

    /// Finds a preset by name (case-insensitive, trimmed) in `model_path`'s group.
    #[must_use]
    pub fn find_preset(&self, model_path: &Path, name: &str) -> Option<&LaunchPreset> {
        let target = name.trim();
        if target.is_empty() {
            return None;
        }
        self.presets_for_model(model_path)
            .iter()
            .find(|preset| preset.name.eq_ignore_ascii_case(target))
    }

    /// Returns the remembered default preset name for `model_path`, if it still exists.
    #[must_use]
    pub fn default_preset_name(&self, model_path: &Path) -> Option<&str> {
        let key = normalize_model_key(model_path);
        let saved_name = self.model_defaults.get(&key)?;
        self.find_preset(model_path, saved_name)
            .map(|preset| preset.name.as_str())
    }

    /// Returns the remembered default [`LaunchPreset`] for `model_path`, if any.
    #[must_use]
    pub fn default_preset(&self, model_path: &Path) -> Option<&LaunchPreset> {
        let name = self.default_preset_name(model_path)?;
        self.find_preset(model_path, name)
    }

    /// Sets or clears the remembered default preset for `model_path`.
    ///
    /// Passing `None` resets the model to built-in default arguments (no custom preset).
    pub fn set_model_default(
        &mut self,
        model_path: &Path,
        preset_name: Option<&str>,
    ) -> Result<(), crate::CoreError> {
        let key = normalize_model_key(model_path);
        match preset_name {
            None => {
                self.model_defaults.remove(&key);
                Ok(())
            }
            Some(name) => {
                let canonical = self
                    .find_preset(model_path, name)
                    .map(|preset| preset.name.clone())
                    .ok_or_else(|| {
                        crate::CoreError::InvalidProfile(format!(
                            "preset '{name}' does not exist in model group"
                        ))
                    })?;
                self.model_defaults.insert(key, canonical);
                Ok(())
            }
        }
    }

    /// Creates a new preset or updates an existing preset (case-insensitive) in `model_path`'s
    /// group, returning its canonical trimmed name.
    pub fn save_preset(
        &mut self,
        model_path: &Path,
        raw_name: &str,
        extra_args: &str,
    ) -> Result<String, crate::CoreError> {
        let name = validate_preset_name(raw_name)?;
        let group = model_group_key(model_path);
        let cleaned_args = extra_args.trim().to_owned();

        let entries = self.groups.entry(group.clone()).or_default();
        if let Some(existing) = entries
            .iter_mut()
            .find(|preset| preset.name.eq_ignore_ascii_case(&name))
        {
            let previous_name = existing.name.clone();
            existing.name.clone_from(&name);
            existing.extra_args = cleaned_args;
            sort_presets(entries);
            if previous_name != name {
                self.repoint_group_defaults(&group, &previous_name, &name);
            }
            return Ok(name);
        }

        if entries.len() >= MAX_PRESETS_PER_GROUP {
            return Err(crate::CoreError::InvalidProfile(format!(
                "preset limit reached ({MAX_PRESETS_PER_GROUP} per model group)"
            )));
        }

        entries.push(LaunchPreset {
            name: name.clone(),
            config_path: None,
            extra_args: cleaned_args,
        });
        sort_presets(entries);
        Ok(name)
    }

    /// Binds or clears the optional Basalt JSON config file path on an existing preset.
    pub fn set_preset_config_path(
        &mut self,
        model_path: &Path,
        preset_name: &str,
        config_path: Option<&str>,
    ) -> Result<(), crate::CoreError> {
        let group = model_group_key(model_path);
        let target = preset_name.trim();
        let Some(entries) = self.groups.get_mut(&group) else {
            return Err(crate::CoreError::InvalidProfile(format!(
                "preset '{preset_name}' does not exist in model group"
            )));
        };
        let Some(entry) = entries
            .iter_mut()
            .find(|preset| preset.name.eq_ignore_ascii_case(target))
        else {
            return Err(crate::CoreError::InvalidProfile(format!(
                "preset '{preset_name}' does not exist in model group"
            )));
        };
        entry.config_path = config_path
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        Ok(())
    }

    /// Duplicates `source_name` into a new uniquely named preset (`<name> 2`, `<name> 3`, ...)
    /// within the same model group, returning the generated name.
    pub fn duplicate_preset(
        &mut self,
        model_path: &Path,
        source_name: &str,
    ) -> Result<String, crate::CoreError> {
        let source = self
            .find_preset(model_path, source_name)
            .cloned()
            .ok_or_else(|| {
                crate::CoreError::InvalidProfile(format!(
                    "preset '{source_name}' does not exist in model group"
                ))
            })?;
        let existing = self.presets_for_model(model_path);
        if existing.len() >= MAX_PRESETS_PER_GROUP {
            return Err(crate::CoreError::InvalidProfile(format!(
                "preset limit reached ({MAX_PRESETS_PER_GROUP} per model group)"
            )));
        }

        let new_name = next_duplicate_name(&source.name, existing);
        let canonical = self.save_preset(model_path, &new_name, &source.extra_args)?;
        if let Some(cfg) = source.config_path.as_deref() {
            let _ = self.set_preset_config_path(model_path, &canonical, Some(cfg));
        }
        Ok(canonical)
    }

    /// Renames `old_name` to `new_raw_name` within `model_path`'s group and migrates all sibling
    /// model default bindings that referenced `old_name`.
    pub fn rename_preset(
        &mut self,
        model_path: &Path,
        old_name: &str,
        new_raw_name: &str,
    ) -> Result<String, crate::CoreError> {
        let new_name = validate_preset_name(new_raw_name)?;
        let group = model_group_key(model_path);
        let Some(entries) = self.groups.get_mut(&group) else {
            return Err(crate::CoreError::InvalidProfile(format!(
                "preset '{old_name}' does not exist in model group"
            )));
        };

        let Some(target_idx) = entries
            .iter()
            .position(|preset| preset.name.eq_ignore_ascii_case(old_name.trim()))
        else {
            return Err(crate::CoreError::InvalidProfile(format!(
                "preset '{old_name}' does not exist in model group"
            )));
        };

        let collides = entries
            .iter()
            .enumerate()
            .any(|(idx, preset)| idx != target_idx && preset.name.eq_ignore_ascii_case(&new_name));
        if collides {
            return Err(crate::CoreError::InvalidProfile(format!(
                "preset '{new_name}' already exists in model group"
            )));
        }

        let previous_name = entries[target_idx].name.clone();
        entries[target_idx].name.clone_from(&new_name);
        sort_presets(entries);
        self.repoint_group_defaults(&group, &previous_name, &new_name);
        Ok(new_name)
    }

    /// Deletes a preset by name (case-insensitive) from `model_path`'s group and clears any
    /// sibling model default bindings that referenced it.
    pub fn delete_preset(&mut self, model_path: &Path, name: &str) -> bool {
        let target = name.trim();
        if target.is_empty() {
            return false;
        }
        let group = model_group_key(model_path);
        let Some(entries) = self.groups.get_mut(&group) else {
            return false;
        };

        let before = entries.len();
        entries.retain(|preset| !preset.name.eq_ignore_ascii_case(target));
        let removed = entries.len() != before;
        if entries.is_empty() {
            self.groups.remove(&group);
        }
        if removed {
            self.model_defaults.retain(|model_key, default_name| {
                let in_same_group = model_group_key(Path::new(model_key)) == group;
                !(in_same_group && default_name.eq_ignore_ascii_case(target))
            });
        }
        removed
    }

    fn repoint_group_defaults(&mut self, group: &str, old_name: &str, new_name: &str) {
        for (model_key, default_name) in &mut self.model_defaults {
            if model_group_key(Path::new(model_key)) == group
                && default_name.eq_ignore_ascii_case(old_name)
            {
                new_name.clone_into(default_name);
            }
        }
    }
}

fn validate_preset_name(raw: &str) -> Result<String, crate::CoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(crate::CoreError::InvalidProfile(
            "preset name cannot be blank".to_owned(),
        ));
    }
    if trimmed.chars().count() > MAX_PRESET_NAME_LEN {
        return Err(crate::CoreError::InvalidProfile(format!(
            "preset name exceeds {MAX_PRESET_NAME_LEN} characters"
        )));
    }
    if let Some(bad) = trimmed.chars().find(|ch| ch.is_control()) {
        return Err(crate::CoreError::InvalidProfile(format!(
            "preset name contains control character ({bad:?})"
        )));
    }
    Ok(trimmed.to_owned())
}

fn sort_presets(entries: &mut [LaunchPreset]) {
    entries.sort_by(|left, right| {
        left.name
            .to_ascii_lowercase()
            .cmp(&right.name.to_ascii_lowercase())
            .then_with(|| left.name.cmp(&right.name))
    });
}

fn next_duplicate_name(base: &str, existing: &[LaunchPreset]) -> String {
    let mut suffix = 2usize;
    loop {
        let suffix_str = format!(" {suffix}");
        let max_base_chars = MAX_PRESET_NAME_LEN.saturating_sub(suffix_str.chars().count());
        let clipped_base: String = base.trim().chars().take(max_base_chars).collect();
        let candidate = format!("{}{suffix_str}", clipped_base.trim_end());
        if !existing
            .iter()
            .any(|preset| preset.name.eq_ignore_ascii_case(&candidate))
        {
            return candidate;
        }
        suffix += 1;
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tempfile::TempDir;

    use super::*;

    fn sibling_models() -> (PathBuf, PathBuf, PathBuf) {
        (
            PathBuf::from(r"D:\models\Qwen4-35B\qwen4-2.75bpw.basalt"),
            PathBuf::from(r"D:\models\Qwen4-35B\qwen4-4.00bpw.basalt"),
            PathBuf::from(r"D:\models\DeepSeek\ds-q4.basalt"),
        )
    }

    #[test]
    fn missing_file_loads_default_and_roundtrips() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("profile").join("presets.json");
        let loaded = PresetStore::load_from_path(&path).expect("default");
        assert_eq!(loaded, PresetStore::default());

        let (m1, _, _) = sibling_models();
        let mut store = PresetStore::default();
        store
            .save_preset(&m1, "150k Long", "--ctx 153600 --kv int8")
            .expect("save");
        store
            .set_model_default(&m1, Some("150k Long"))
            .expect("set default");
        store.save_to_path(&path).expect("write");

        let reloaded = PresetStore::load_from_path(&path).expect("reload");
        assert_eq!(reloaded, store);
    }

    #[test]
    fn unsupported_schema_version_is_rejected() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("presets.json");
        std::fs::write(&path, r#"{"schema_version":99}"#).expect("write");
        assert!(PresetStore::load_from_path(&path).is_err());
    }

    #[test]
    fn sibling_models_share_pool_but_keep_independent_defaults() {
        let (m1, m2, other) = sibling_models();
        let mut store = PresetStore::default();
        store
            .save_preset(&m1, "Long 150k", "--ctx 153600")
            .expect("save long");
        store
            .save_preset(&m2, "Fast 32k", "--ctx 32768 --drafter dflash2")
            .expect("save fast");

        // Both sibling files see the same sorted pool; another directory is isolated.
        let names: Vec<&str> = store
            .presets_for_model(&m1)
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(names, vec!["Fast 32k", "Long 150k"]);
        assert_eq!(store.presets_for_model(&m2).len(), 2);
        assert!(store.presets_for_model(&other).is_empty());

        // Each `.basalt` remembers its own default independently.
        store
            .set_model_default(&m1, Some("Long 150k"))
            .expect("bind m1");
        store
            .set_model_default(&m2, Some("Fast 32k"))
            .expect("bind m2");
        assert_eq!(store.default_preset_name(&m1), Some("Long 150k"));
        assert_eq!(store.default_preset_name(&m2), Some("Fast 32k"));
        assert_eq!(store.default_preset_name(&other), None);

        // Clearing m1 does not touch m2.
        store.set_model_default(&m1, None).expect("clear m1");
        assert_eq!(store.default_preset_name(&m1), None);
        assert_eq!(store.default_preset_name(&m2), Some("Fast 32k"));
    }

    #[test]
    fn duplicate_rename_and_delete_maintain_defaults_and_uniqueness() {
        let (m1, m2, _) = sibling_models();
        let mut store = PresetStore::default();
        store
            .save_preset(&m1, "Balanced", "--kv int8")
            .expect("save");
        let dup1 = store.duplicate_preset(&m1, "Balanced").expect("dup 1");
        let dup2 = store.duplicate_preset(&m1, "Balanced").expect("dup 2");
        assert_eq!(dup1, "Balanced 2");
        assert_eq!(dup2, "Balanced 3");

        store
            .set_model_default(&m1, Some("Balanced"))
            .expect("bind m1");
        store
            .set_model_default(&m2, Some("Balanced 2"))
            .expect("bind m2");

        // Renaming to an existing sibling name fails.
        assert!(store.rename_preset(&m1, "Balanced", "balanced 2").is_err());

        // Valid rename migrates bindings in the same group.
        let renamed = store
            .rename_preset(&m1, "Balanced", "Daily Driver")
            .expect("rename");
        assert_eq!(renamed, "Daily Driver");
        assert_eq!(store.default_preset_name(&m1), Some("Daily Driver"));
        assert_eq!(store.default_preset_name(&m2), Some("Balanced 2"));

        // Deleting clears only bindings to the deleted preset.
        assert!(store.delete_preset(&m1, "Daily Driver"));
        assert_eq!(store.default_preset_name(&m1), None);
        assert_eq!(store.default_preset_name(&m2), Some("Balanced 2"));
    }

    #[test]
    fn validation_rejects_blank_control_too_long_and_overflow() {
        let (m1, _, _) = sibling_models();
        let mut store = PresetStore::default();
        assert!(store.save_preset(&m1, "   ", "--kv int8").is_err());
        assert!(store.save_preset(&m1, "bad\nname", "--kv int8").is_err());
        let too_long = "a".repeat(MAX_PRESET_NAME_LEN + 1);
        assert!(store.save_preset(&m1, &too_long, "").is_err());

        for idx in 0..MAX_PRESETS_PER_GROUP {
            store
                .save_preset(&m1, &format!("Set {idx}"), "")
                .expect("within limit");
        }
        assert!(store.save_preset(&m1, "Overflow", "").is_err());
        // Overwriting an existing name still succeeds at capacity.
        assert!(store.save_preset(&m1, "set 0", "--kv fp8").is_ok());
    }
}
