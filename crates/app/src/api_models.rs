//! Persistent model hash index, API alias store, and config JSON alias synchronization.
//!
//! Two small profile files back the auto-load feature:
//! - `profile/models.json`: content SHA-256 index of models explicitly added to the model
//!   library (imports, hub downloads, or scan results the user adds).
//! - `profile/api_models.json`: per-model-hash aliases and the single auto-load default per alias.
//!
//! Aliases are shared labels: several model hashes may use the same alias, but
//! `auto_load_defaults` maps each alias to at most one model hash.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use basalt_engines::basalt_config::EditableBasaltConfig;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// Schema version of `profile/models.json`.
pub(crate) const MODEL_INDEX_SCHEMA_VERSION: u32 = 1;

/// Schema version of `profile/api_models.json`.
pub(crate) const API_MODELS_SCHEMA_VERSION: u32 = 1;

/// Default idle auto-unload timeout in minutes.
pub(crate) const DEFAULT_IDLE_UNLOAD_MINUTES: u32 = 30;

/// Selectable idle auto-unload timeouts (0 = never unload).
pub(crate) const IDLE_UNLOAD_OPTIONS: [u32; 5] = [0, 5, 15, 30, 60];

/// Maximum alias length (mirrors the engine launch-profile alias bound).
pub(crate) const MAX_ALIAS_LEN: usize = 64;

/// Returns the current wall-clock time in Unix epoch milliseconds.
pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Case-insensitive normalized filesystem path key for lookup maps.
pub(crate) fn path_key(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let trimmed = if raw.len() > 1 {
        raw.trim_end_matches('/')
    } else {
        raw.as_str()
    };
    trimmed.to_ascii_lowercase()
}

/// One indexed model file entry in `profile/models.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ModelIndexEntry {
    /// Absolute or portable path as discovered.
    pub path: String,
    /// Display name (file stem).
    pub name: String,
    /// File size in bytes at index time.
    pub size: u64,
    /// File modification time in Unix epoch milliseconds.
    pub mtime_ms: u64,
    /// Lowercase hex SHA-256 of the model file contents.
    pub sha256: String,
    /// When the hash was recorded.
    #[serde(default)]
    pub updated_unix_ms: u64,
}

/// Persistent hash index of local model files.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ModelIndex {
    /// Schema version of this file.
    pub schema_version: u32,
    /// Entries keyed by normalized path (`path_key`).
    pub models: BTreeMap<String, ModelIndexEntry>,
}

impl Default for ModelIndex {
    fn default() -> Self {
        Self {
            schema_version: MODEL_INDEX_SCHEMA_VERSION,
            models: BTreeMap::new(),
        }
    }
}

impl ModelIndex {
    /// Loads the model index from `path`, falling back to an empty index on errors.
    pub(crate) fn load_from_path(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Self>(&raw).ok())
            .filter(|index| index.schema_version == MODEL_INDEX_SCHEMA_VERSION)
            .unwrap_or_default()
    }

    /// Persists the model index atomically (temp file + rename).
    pub(crate) fn save_to_path(&self, path: &Path) -> Result<(), String> {
        write_json_atomic(path, self)
    }

    /// Finds an entry by lowercase SHA-256.
    pub(crate) fn entry_by_hash(&self, hash: &str) -> Option<&ModelIndexEntry> {
        self.models
            .values()
            .find(|entry| entry.sha256.eq_ignore_ascii_case(hash))
    }

    /// Finds an entry by filesystem path.
    pub(crate) fn entry_by_path(&self, path: &Path) -> Option<&ModelIndexEntry> {
        self.models.get(&path_key(path))
    }

    /// Inserts or replaces an entry keyed by its normalized path.
    pub(crate) fn upsert(&mut self, entry: ModelIndexEntry) {
        self.models.insert(path_key(Path::new(&entry.path)), entry);
    }

    /// Drops every entry whose normalized path key is not in `keep`; returns whether
    /// anything changed.
    pub(crate) fn retain_paths(&mut self, keep: &BTreeSet<String>) -> bool {
        let before = self.models.len();
        self.models.retain(|key, _| keep.contains(key));
        self.models.len() != before
    }
}

/// Writes JSON to `path` via a sibling temp file and rename.
pub(crate) fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create {}: {err}", parent.display()))?;
    }
    let text = serde_json::to_string_pretty(value)
        .map_err(|err| format!("failed to serialize {}: {err}", path.display()))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text + "\n")
        .map_err(|err| format!("failed to write {}: {err}", tmp.display()))?;
    if path.exists() {
        std::fs::remove_file(path)
            .map_err(|err| format!("failed to replace {}: {err}", path.display()))?;
    }
    std::fs::rename(&tmp, path).map_err(|err| {
        let _ = std::fs::remove_file(&tmp);
        format!("failed to finalize {}: {err}", path.display())
    })
}

/// Returns `(size, mtime_ms)` for a file.
pub(crate) fn file_signature(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    Some((meta.len(), mtime_ms))
}

/// Computes a fresh index entry (hash included) for `path`.
pub(crate) fn build_index_entry(path: &Path) -> Result<ModelIndexEntry, String> {
    let (size, mtime_ms) =
        file_signature(path).ok_or_else(|| format!("cannot stat {}", path.display()))?;
    let sha256 = basalt_hub::download::sha256_file(path)
        .map_err(|err| format!("failed to hash {}: {err}", path.display()))?
        .to_ascii_lowercase();
    let name = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "unnamed".to_owned());
    Ok(ModelIndexEntry {
        path: path.to_string_lossy().into_owned(),
        name,
        size,
        mtime_ms,
        sha256,
        updated_unix_ms: now_unix_ms(),
    })
}

/// Validates and normalizes a user-entered API alias.
pub(crate) fn validate_alias(raw: &str) -> Result<String, String> {
    let alias = raw.trim();
    if alias.is_empty() {
        return Err("alias cannot be empty".to_owned());
    }
    if alias.chars().count() > MAX_ALIAS_LEN {
        return Err(format!("alias exceeds {MAX_ALIAS_LEN} characters"));
    }
    if alias
        .chars()
        .any(|c| c.is_control() || matches!(c, '"' | '\\'))
    {
        return Err("alias contains unsupported characters".to_owned());
    }
    Ok(alias.to_owned())
}

/// Per-model-hash API alias state.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ApiModelEntry {
    /// Public API alias for this model hash.
    pub alias: String,
    /// Where the first alias value came from (`config` or `stem`).
    pub alias_seeded_from: String,
    /// Whether the user edited the alias in Basalt UI.
    pub alias_user_edited: bool,
    /// Unix epoch milliseconds of the last successful token-producing request.
    pub last_success_unix_ms: u64,
}

impl Default for ApiModelEntry {
    fn default() -> Self {
        Self {
            alias: String::new(),
            alias_seeded_from: "stem".to_owned(),
            alias_user_edited: false,
            last_success_unix_ms: 0,
        }
    }
}

/// Persistent API alias store (`profile/api_models.json`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ApiModelsStore {
    /// Schema version.
    pub schema_version: u32,
    /// Idle auto-unload timeout in minutes (0 = disabled).
    pub idle_unload_minutes: u32,
    /// Per-model-hash entries.
    pub models: BTreeMap<String, ApiModelEntry>,
    /// Single auto-load default model hash per alias (alias -> sha256).
    pub auto_load_defaults: BTreeMap<String, String>,
}

impl Default for ApiModelsStore {
    fn default() -> Self {
        Self {
            schema_version: API_MODELS_SCHEMA_VERSION,
            idle_unload_minutes: DEFAULT_IDLE_UNLOAD_MINUTES,
            models: BTreeMap::new(),
            auto_load_defaults: BTreeMap::new(),
        }
    }
}

/// Result of resolving an external request `model` string against the alias store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AliasResolution {
    /// Alias is configured and has a single auto-load default model.
    AutoLoad {
        /// Canonical alias stored for the target model.
        alias: String,
        /// Default model hash.
        hash: String,
    },
    /// Alias belongs to a known model but has no auto-load default.
    NotEnabled {
        /// Alias as stored.
        alias: String,
        /// A model hash using this alias.
        hash: String,
    },
    /// No model uses this alias.
    Unknown,
}

impl ApiModelsStore {
    /// Loads the alias store from `path`, falling back to defaults on errors.
    pub(crate) fn load_from_path(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Self>(&raw).ok())
            .filter(|store| store.schema_version == API_MODELS_SCHEMA_VERSION)
            .unwrap_or_default()
    }

    /// Persists the alias store atomically.
    pub(crate) fn save_to_path(&self, path: &Path) -> Result<(), String> {
        write_json_atomic(path, self)
    }

    /// Ensures a model hash has an entry, seeding the alias once from config or stem.
    pub(crate) fn ensure_entry(
        &mut self,
        hash: &str,
        config_alias: Option<&str>,
        fallback_name: &str,
    ) -> bool {
        if self.models.contains_key(hash) {
            return false;
        }
        let seeded_config = config_alias.and_then(|raw| validate_alias(raw).ok());
        let (alias, source) = if let Some(alias) = seeded_config {
            (alias, "config")
        } else {
            let alias = validate_alias(fallback_name).unwrap_or_else(|_| "unnamed".to_owned());
            (alias, "stem")
        };
        self.models.insert(
            hash.to_owned(),
            ApiModelEntry {
                alias,
                alias_seeded_from: source.to_owned(),
                alias_user_edited: false,
                last_success_unix_ms: 0,
            },
        );
        true
    }

    /// Changes the alias of a model hash, moving its auto-load default binding if it owned one.
    ///
    /// When the new alias is already used as an auto-load default by another model, that
    /// existing default is kept (one alias can only have one default model).
    pub(crate) fn set_alias(&mut self, hash: &str, raw_alias: &str) -> Result<(), String> {
        let alias = validate_alias(raw_alias)?;
        let Some(old_alias) = self.models.get(hash).map(|e| e.alias.clone()) else {
            return Err("model hash has no alias entry".to_owned());
        };
        if old_alias == alias {
            if let Some(entry) = self.models.get_mut(hash) {
                entry.alias_user_edited = true;
                "user".clone_into(&mut entry.alias_seeded_from);
            }
            return Ok(());
        }
        let was_default = self.auto_load_defaults.iter().any(|(key, value)| {
            key.eq_ignore_ascii_case(&old_alias) && value.eq_ignore_ascii_case(hash)
        });
        if let Some(entry) = self.models.get_mut(hash) {
            entry.alias.clone_from(&alias);
            entry.alias_user_edited = true;
            "user".clone_into(&mut entry.alias_seeded_from);
        }
        if was_default {
            self.auto_load_defaults.retain(|key, value| {
                !(key.eq_ignore_ascii_case(&old_alias) && value.eq_ignore_ascii_case(hash))
            });
            let target_taken = self
                .auto_load_defaults
                .iter()
                .any(|(key, _)| key.eq_ignore_ascii_case(&alias));
            if !target_taken {
                self.auto_load_defaults.insert(alias, hash.to_owned());
            }
        }
        Ok(())
    }

    /// Returns whether `hash` is the auto-load default for `alias`.
    pub(crate) fn is_default_for(&self, alias: &str, hash: &str) -> bool {
        self.auto_load_defaults
            .iter()
            .any(|(key, value)| key.eq_ignore_ascii_case(alias) && value.eq_ignore_ascii_case(hash))
    }

    /// Sets or clears the single auto-load default model for `alias`.
    pub(crate) fn set_default(&mut self, alias: &str, hash: Option<&str>) {
        self.auto_load_defaults
            .retain(|key, _| !key.eq_ignore_ascii_case(alias));
        if let Some(hash) = hash {
            self.auto_load_defaults
                .insert(alias.to_owned(), hash.to_owned());
        }
    }

    /// Keeps only entries and auto-load defaults whose hash is in `keep`
    /// (case-insensitive); returns whether anything changed.
    pub(crate) fn retain_hashes(&mut self, keep: &BTreeSet<String>) -> bool {
        let kept = |hash: &str| {
            keep.iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(hash))
        };
        let before = (self.models.len(), self.auto_load_defaults.len());
        self.models.retain(|hash, _| kept(hash));
        self.auto_load_defaults.retain(|_, hash| kept(hash));
        (self.models.len(), self.auto_load_defaults.len()) != before
    }

    /// Removes the entry for `hash` and every auto-load default bound to it
    /// (case-insensitive); returns whether anything was removed.
    pub(crate) fn remove_hash(&mut self, hash: &str) -> bool {
        let entry_key = self
            .models
            .keys()
            .find(|key| key.eq_ignore_ascii_case(hash))
            .cloned();
        let entry_removed = entry_key.is_some_and(|key| self.models.remove(&key).is_some());
        let defaults_before = self.auto_load_defaults.len();
        self.auto_load_defaults
            .retain(|_, value| !value.eq_ignore_ascii_case(hash));
        entry_removed || self.auto_load_defaults.len() != defaults_before
    }

    /// Resolves a request `model` string (case-insensitive alias match).
    pub(crate) fn resolve_alias(&self, input: &str) -> AliasResolution {
        if let Some((key, hash)) = self
            .auto_load_defaults
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(input))
        {
            let canonical = self
                .models
                .get(hash)
                .map_or_else(|| (*key).clone(), |entry| entry.alias.clone());
            return AliasResolution::AutoLoad {
                alias: canonical,
                hash: (*hash).clone(),
            };
        }
        if let Some((hash, entry)) = self
            .models
            .iter()
            .find(|(_, entry)| entry.alias.eq_ignore_ascii_case(input))
        {
            return AliasResolution::NotEnabled {
                alias: entry.alias.clone(),
                hash: hash.clone(),
            };
        }
        AliasResolution::Unknown
    }

    /// Records the last successful token-producing request for a model hash.
    pub(crate) fn mark_last_success(&mut self, hash: &str, unix_ms: u64) -> bool {
        if let Some(entry) = self.models.get_mut(hash) {
            entry.last_success_unix_ms = unix_ms;
            true
        } else {
            false
        }
    }
}

/// Reads `models[0].alias` from a Basalt config JSON file.
pub(crate) fn read_config_alias(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    value
        .get("models")?
        .get(0)?
        .get("alias")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

/// Reads `models[0].model` from a Basalt config JSON file.
pub(crate) fn read_config_model_path(path: &Path) -> Option<PathBuf> {
    let raw = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    value
        .get("models")?
        .get(0)?
        .get("model")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Writes `models[0].alias` into an existing Basalt config JSON file, preserving other fields.
pub(crate) fn write_alias_to_config(path: &Path, alias: &str) -> Result<bool, String> {
    if !path.is_file() {
        return Ok(false);
    }
    let mut cfg = EditableBasaltConfig::load_from_path(path)?;
    if cfg.alias == alias {
        return Ok(false);
    }
    alias.clone_into(&mut cfg.alias);
    cfg.save_to_path(path)?;
    Ok(true)
}

/// Alias change that open UI editors should reflect without discarding other form edits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConfigAliasChange {
    /// Config file whose `models[0].alias` changed.
    pub config_path: PathBuf,
    /// Canonical alias to display.
    pub alias: String,
}

/// Event emitted when a watched config JSON file changes on disk.
#[derive(Clone, Debug)]
pub(crate) struct ConfigFileEvent {
    /// Config file path.
    pub config_path: PathBuf,
    /// `models[0].model` value, when present.
    pub model_path: Option<PathBuf>,
    /// `models[0].alias` value, when present (empty means cleared).
    pub alias: String,
}

/// Shared state between the config file watcher thread and the UI loop.
#[derive(Clone, Default)]
pub(crate) struct ConfigWatcherShared {
    /// Additional config files to watch outside `profile/configs` (bound presets/active config).
    pub extra_paths: Arc<Mutex<BTreeSet<PathBuf>>>,
    /// Detected changes waiting for the UI loop to apply.
    pub events: Arc<Mutex<Vec<ConfigFileEvent>>>,
}

impl ConfigWatcherShared {
    /// Replaces the extra watched file list.
    pub(crate) fn set_extra_paths(&self, paths: impl IntoIterator<Item = PathBuf>) {
        let set: BTreeSet<PathBuf> = paths.into_iter().collect();
        *self.extra_paths.lock() = set;
    }

    /// Drains pending config change events.
    pub(crate) fn take_events(&self) -> Vec<ConfigFileEvent> {
        std::mem::take(&mut *self.events.lock())
    }
}

/// Spawns the background config-file watcher (1s polling, no UI thread blocking).
pub(crate) fn spawn_config_watcher(shared: ConfigWatcherShared, configs_dir: PathBuf) {
    basalt_platform::spawn_thread("basalt-config-watch", move || {
        let mut seen: BTreeMap<PathBuf, (u64, u64)> = BTreeMap::new();
        let mut primed = false;
        loop {
            let mut paths = BTreeSet::new();
            if configs_dir.is_dir()
                && let Ok(entries) = std::fs::read_dir(&configs_dir)
            {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path
                        .extension()
                        .and_then(std::ffi::OsStr::to_str)
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
                    {
                        paths.insert(path);
                    }
                }
            }
            paths.extend(shared.extra_paths.lock().iter().cloned());
            for path in &paths {
                let Some(sig) = file_signature(path) else {
                    seen.remove(path);
                    continue;
                };
                match seen.get(path) {
                    Some(prev) if *prev != sig => {
                        seen.insert(path.clone(), sig);
                        if let Some(event) = read_config_event(path) {
                            shared.events.lock().push(event);
                        }
                    }
                    Some(_) => {}
                    None => {
                        seen.insert(path.clone(), sig);
                        if primed && let Some(event) = read_config_event(path) {
                            shared.events.lock().push(event);
                        }
                    }
                }
            }
            seen.retain(|path, _| paths.contains(path));
            primed = true;
            std::thread::sleep(Duration::from_millis(1000));
        }
    });
}

fn read_config_event(path: &Path) -> Option<ConfigFileEvent> {
    let raw = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let model_path = value
        .get("models")?
        .get(0)?
        .get("model")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let alias = value
        .get("models")?
        .get(0)?
        .get("alias")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    Some(ConfigFileEvent {
        config_path: path.to_path_buf(),
        model_path,
        alias,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alias_store_allows_shared_aliases_with_single_default() {
        let mut store = ApiModelsStore::default();
        store.ensure_entry("hash-a", Some("qwen4"), "model-a");
        store.ensure_entry("hash-b", Some("qwen4"), "model-b");
        assert_eq!(store.models["hash-a"].alias, "qwen4");
        assert_eq!(store.models["hash-b"].alias, "qwen4");
        store.set_default("qwen4", Some("hash-a"));
        assert!(store.is_default_for("qwen4", "hash-a"));
        store.set_default("qwen4", Some("hash-b"));
        assert!(!store.is_default_for("qwen4", "hash-a"));
        assert!(store.is_default_for("qwen4", "hash-b"));
        assert_eq!(
            store.resolve_alias("QWEN4"),
            AliasResolution::AutoLoad {
                alias: "qwen4".to_owned(),
                hash: "hash-b".to_owned()
            }
        );
        assert_eq!(store.resolve_alias("other"), AliasResolution::Unknown);
    }

    #[test]
    fn resolve_not_enabled_and_case_insensitive() {
        let mut store = ApiModelsStore::default();
        store.ensure_entry("hash-a", Some("Qwen4"), "model-a");
        assert_eq!(
            store.resolve_alias("qwen4"),
            AliasResolution::NotEnabled {
                alias: "Qwen4".to_owned(),
                hash: "hash-a".to_owned()
            }
        );
        assert_eq!(store.resolve_alias("qwen"), AliasResolution::Unknown);
    }

    #[test]
    fn renaming_default_alias_moves_default_unless_target_taken() {
        let mut store = ApiModelsStore::default();
        store.ensure_entry("hash-a", Some("old"), "a");
        store.set_default("old", Some("hash-a"));
        store.set_alias("hash-a", "new").expect("rename");
        assert!(!store.auto_load_defaults.contains_key("old"));
        assert_eq!(
            store.auto_load_defaults.get("new").map(String::as_str),
            Some("hash-a")
        );

        store.ensure_entry("hash-b", Some("other"), "b");
        store.set_default("other", Some("hash-b"));
        store.set_alias("hash-a", "other").expect("merge");
        assert_eq!(
            store.auto_load_defaults.get("other").map(String::as_str),
            Some("hash-b")
        );
    }

    #[test]
    fn retain_and_remove_helpers_compare_hashes_case_insensitively() {
        let mut store = ApiModelsStore::default();
        store.ensure_entry("HASH-A", Some("alias-a"), "model-a");
        store.ensure_entry("hash-b", Some("alias-b"), "model-b");
        store.set_default("alias-a", Some("HASH-A"));
        store.set_default("alias-b", Some("hash-b"));

        let mut keep = BTreeSet::new();
        keep.insert("hash-a".to_owned());
        assert!(store.retain_hashes(&keep));
        assert!(store.models.contains_key("HASH-A"));
        assert!(!store.models.contains_key("hash-b"));
        assert!(store.is_default_for("alias-a", "HASH-A"));
        assert!(!store.is_default_for("alias-b", "hash-b"));
        assert!(!store.retain_hashes(&keep), "second prune is a no-op");

        assert!(store.remove_hash("hash-A"));
        assert!(!store.models.contains_key("HASH-A"));
        assert!(!store.is_default_for("alias-a", "HASH-A"));
        assert!(!store.remove_hash("hash-a"), "already gone");

        let mut index = ModelIndex::default();
        index.upsert(ModelIndexEntry {
            path: "C:/models/a.basalt".to_owned(),
            name: "a".to_owned(),
            size: 10,
            mtime_ms: 20,
            sha256: "hash-a".to_owned(),
            updated_unix_ms: 1,
        });
        index.upsert(ModelIndexEntry {
            path: "C:/models/b.basalt".to_owned(),
            name: "b".to_owned(),
            size: 10,
            mtime_ms: 20,
            sha256: "hash-b".to_owned(),
            updated_unix_ms: 1,
        });
        let mut keep_paths = BTreeSet::new();
        keep_paths.insert(path_key(Path::new("C:/Models/a.basalt")));
        assert!(index.retain_paths(&keep_paths));
        assert_eq!(index.models.len(), 1);
        assert!(
            index
                .entry_by_path(Path::new("c:/models/a.basalt"))
                .is_some()
        );
        assert!(!index.retain_paths(&keep_paths), "second prune is a no-op");
    }

    #[test]
    fn entry_roundtrip_and_lookup() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("models.json");
        let mut index = ModelIndex::default();
        index.upsert(ModelIndexEntry {
            path: "C:/models/a.basalt".to_owned(),
            name: "a".to_owned(),
            size: 10,
            mtime_ms: 20,
            sha256: "ABCDEF".to_owned(),
            updated_unix_ms: 1,
        });
        index.save_to_path(&path).expect("save");
        let loaded = ModelIndex::load_from_path(&path);
        assert_eq!(
            loaded.entry_by_hash("abcdef").map(|e| e.name.as_str()),
            Some("a")
        );
        assert!(
            loaded
                .entry_by_path(Path::new("c:/models/a.basalt"))
                .is_some()
        );
    }
}
