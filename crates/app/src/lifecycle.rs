//! API model runtime: content-hash indexing, alias synchronization, on-demand auto-load,
//! successful-request tracking, and idle auto-unload.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use basalt_core::launch::LaunchProfile;
use basalt_core::presets::PresetStore;
use basalt_engines::basalt::{BasaltEngine, discover_basalt_build};
use basalt_engines::basalt_config::sync_config_before_launch;
use basalt_engines::contract::{Engine, EngineBuild, EngineId};
use basalt_engines::raw_args::build_raw_launch;
use basalt_engines::supervisor::{EngineStatus, Supervisor};
use basalt_gateway::{AutoLoadError, ModelHost, ModelsView, ReadyTarget};
use parking_lot::{Condvar, Mutex};

use crate::api_models::{
    AliasResolution, ApiModelsStore, ConfigAliasChange, ConfigFileEvent, IDLE_UNLOAD_OPTIONS,
    ModelIndex, ModelIndexEntry, build_index_entry, file_signature, now_unix_ms, path_key,
    read_config_alias, read_config_model_path, validate_alias, write_alias_to_config,
};

/// Maximum time a request waits for an on-demand model load, in seconds.
pub(crate) const AUTO_LOAD_TIMEOUT_SECS: u64 = 180;

/// Background maintenance tick interval, in milliseconds.
const TICK_INTERVAL_MS: u64 = 1000;

/// Upstream /v1/models cache refresh interval while the engine is ready, in milliseconds.
const HELP_REFRESH_INTERVAL_MS: u64 = 2000;

/// Stable created timestamp used by the minimal static /v1/models payloads.
const STATIC_MODEL_CREATED_UNIX_SECS: u64 = 1_767_225_600;

/// Launch inputs the shell keeps in sync with the runtime.
#[derive(Clone, Debug, Default)]
pub(crate) struct LaunchContext {
    /// Active Basalt executable path (file or directory), as configured in the UI.
    pub exe_path: Option<String>,
    /// Snapshot of persisted launch presets.
    pub presets: PresetStore,
    /// Current external gateway port; the engine listens on port + 1.
    pub gateway_port: u16,
}

#[derive(Clone, Debug)]
struct ModelIdentity {
    alias: String,
    model_path: Option<PathBuf>,
    hash: Option<String>,
}

#[derive(Clone, Debug)]
struct StartInfo {
    identity: ModelIdentity,
    dispatched: bool,
}

#[derive(Debug, Default)]
struct LifecycleInner {
    starting: Option<StartInfo>,
    running: Option<ModelIdentity>,
    last_activity_unix_ms: u64,
    in_flight: usize,
}

enum IndexJob {
    IndexPaths(Vec<PathBuf>),
    SyncConfigs,
}

struct RuntimeInner {
    supervisor: Supervisor,
    index: Mutex<ModelIndex>,
    index_path: PathBuf,
    store: Mutex<ApiModelsStore>,
    store_path: PathBuf,
    context: Mutex<LaunchContext>,
    watcher: crate::api_models::ConfigWatcherShared,
    extra_configs: Mutex<BTreeSet<PathBuf>>,
    lifecycle: Mutex<LifecycleInner>,
    cv: Condvar,
    generation: AtomicU64,
    alias_events: Mutex<Vec<ConfigAliasChange>>,
    index_tx: Mutex<Sender<IndexJob>>,
    initial_store_mtime_ms: Option<u64>,
    last_help_refresh_ms: AtomicU64,
    help_models_json: Mutex<Option<(u16, String)>>,
}

impl RuntimeInner {
    fn bump(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    fn push_alias_event(&self, config_path: PathBuf, alias: String) {
        self.alias_events
            .lock()
            .push(ConfigAliasChange { config_path, alias });
        self.bump();
    }

    fn save_store(&self, store: &ApiModelsStore) -> Result<(), String> {
        store.save_to_path(&self.store_path)
    }

    fn save_index(&self, index: &ModelIndex) -> Result<(), String> {
        index.save_to_path(&self.index_path)
    }
}

/// Shared handle used by the shell UI and the gateway model host.
#[derive(Clone)]
pub(crate) struct ApiRuntime {
    inner: Arc<RuntimeInner>,
}

/// One row shown in the API models settings panel.
#[derive(Clone, Debug)]
pub(crate) struct ApiModelRow {
    /// Lowercase content hash.
    pub hash: String,
    /// Model file stem.
    pub name: String,
    /// Model file path.
    pub path: PathBuf,
    /// Current public alias.
    pub alias: String,
    /// Whether this model is the alias's single auto-load default.
    pub is_auto_default: bool,
    /// Unix epoch milliseconds of the last successful token-producing request.
    pub last_success_unix_ms: u64,
    /// Whether this exact model is currently running.
    pub is_running: bool,
    /// Whether this exact model is currently loading.
    pub is_loading: bool,
}

/// Short display form of a SHA-256 hash.
#[must_use]
pub(crate) fn short_hash(hash: &str) -> String {
    hash.chars().take(12).collect()
}

/// Model file summary displayed in the API models explanation panel.
#[derive(Clone, Debug)]
pub(crate) struct ApiModelSummary {
    /// Model file stem.
    pub name: String,
    /// Model file path.
    pub path: PathBuf,
    /// Short content hash.
    pub hash_short: String,
}

/// Explanation row for one alias in the API models help panel.
#[derive(Clone, Debug)]
pub(crate) struct ApiHelpAliasRow {
    /// Alias name as stored.
    pub alias: String,
    /// Model bound as the alias's auto-load default, if any.
    pub default_model: Option<ApiModelSummary>,
    /// Config description for the default model.
    pub default_config: String,
    /// Actual running or loading state label (Ready, Starting, Idle).
    pub actual_state: String,
    /// Actual running or loading model backing this alias.
    pub actual_model: Option<ApiModelSummary>,
    /// Config description for the actual running/loading model.
    pub actual_config: String,
}

/// Snapshot rendered by the API models explanation panel.
#[derive(Clone, Debug)]
pub(crate) struct ApiHelpSnapshot {
    /// Human-readable engine state label.
    pub state_label: String,
    /// Actual current /v1/models response body, when available.
    pub models_json: Option<String>,
    /// Per-alias default versus actual model details.
    pub aliases: Vec<ApiHelpAliasRow>,
}

fn model_stem(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .filter(|stem| !stem.trim().is_empty())
        .unwrap_or_else(|| "unnamed".to_owned())
}

fn static_models_json(aliases: &[String]) -> String {
    let data: Vec<serde_json::Value> = aliases
        .iter()
        .map(|alias| {
            serde_json::json!({
                "id": alias,
                "object": "model",
                "created": STATIC_MODEL_CREATED_UNIX_SECS,
                "owned_by": "basalt-ui",
            })
        })
        .collect();
    serde_json::to_string_pretty(&serde_json::json!({ "object": "list", "data": data }))
        .unwrap_or_else(|_| "{\"object\":\"list\",\"data\":[]}".to_owned())
}

fn resolve_build(ctx: &LaunchContext) -> Option<EngineBuild> {
    if let Some(raw) = ctx
        .exe_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let candidate = PathBuf::from(raw);
        if candidate.is_dir() {
            return discover_basalt_build(&candidate, Some(raw));
        }
        if candidate.is_file() {
            return Some(EngineBuild {
                engine_id: EngineId::Basalt,
                executable: candidate,
                version: None,
            });
        }
    }
    let engines_dir = basalt_platform::paths::engines_dir().ok()?;
    discover_basalt_build(&engines_dir, None)
}

fn describe_model_launch(ctx: &LaunchContext, model_path: &Path) -> String {
    let stem = model_stem(model_path);
    if let Ok(params_dir) = basalt_platform::paths::params_dir() {
        let params_path = params_dir.join(format!("{stem}.launch.json"));
        if params_path.is_file() {
            return format!(".launch.json: {}", params_path.display());
        }
    }
    let internal_port = ctx.gateway_port.saturating_add(1);
    if let Some(preset) = ctx.presets.default_preset(model_path) {
        let extra = preset.extra_args.trim();
        if let Some(cfg) = preset
            .config_path
            .as_deref()
            .map(PathBuf::from)
            .filter(|path| path.is_file())
        {
            if extra.is_empty() {
                return format!("preset \"{}\" -> config {}", preset.name, cfg.display());
            }
            return format!(
                "preset \"{}\" -> config {} (extra args: {extra})",
                preset.name,
                cfg.display()
            );
        }
        if !extra.is_empty() {
            let cmd = crate::compose_plan_a_launch_args(
                Some(model_path),
                None,
                Some(extra),
                internal_port,
                "",
            );
            return format!("preset \"{}\" -> {cmd}", preset.name);
        }
    }
    let cmd = crate::compose_plan_a_launch_args(Some(model_path), None, None, internal_port, "");
    format!("auto default -> {cmd}")
}

fn plan_auto_launch(
    ctx: &LaunchContext,
    alias: &str,
    hash: &str,
    model_path: &Path,
) -> Result<basalt_engines::contract::LaunchSpec, String> {
    let build = resolve_build(ctx).ok_or_else(|| {
        "basalt.exe not found; configure its path in Settings or place it under data/engines"
            .to_owned()
    })?;
    if !model_path.is_file() {
        return Err(format!("model file not found: {}", model_path.display()));
    }
    let internal_port = ctx.gateway_port.saturating_add(1);
    let stem = model_stem(model_path);
    let params_path = basalt_platform::paths::params_dir()
        .ok()
        .map(|dir| dir.join(format!("{stem}.launch.json")));
    if let Some(path) = params_path.filter(|p| p.is_file()) {
        let mut profile =
            LaunchProfile::load_from_path(&path, &stem).map_err(|err| err.to_string())?;
        profile.alias = Some(alias.to_owned());
        let run_dir = basalt_platform::paths::data_dir()
            .map_err(|err| err.to_string())?
            .join("run")
            .join("api-models")
            .join(short_hash(hash));
        return BasaltEngine
            .build_launch(&build, model_path, &profile, &run_dir, internal_port)
            .map_err(|err| err.to_string());
    }

    let preset = ctx.presets.default_preset(model_path).cloned();
    let preset_args = preset
        .as_ref()
        .map(|p| p.extra_args.clone())
        .filter(|args| !args.trim().is_empty());
    let cfg_path = preset
        .as_ref()
        .and_then(|p| p.config_path.clone())
        .map(PathBuf::from)
        .filter(|path| path.is_file());
    let args = if let Some(cfg) = cfg_path {
        let cleaned =
            sync_config_before_launch(&cfg, Some(model_path), preset_args.as_deref().unwrap_or(""))
                .map_err(|err| format!("failed to sync config {}: {err}", cfg.display()))?;
        write_alias_to_config(&cfg, alias)
            .map_err(|err| format!("failed to write alias into {}: {err}", cfg.display()))?;
        let cleaned = cleaned.trim();
        let preset_for_launch = (!cleaned.is_empty()).then_some(cleaned);
        crate::compose_plan_a_launch_args(
            Some(model_path),
            Some(&cfg),
            preset_for_launch,
            internal_port,
            "",
        )
    } else {
        crate::compose_plan_a_launch_args(
            Some(model_path),
            None,
            preset_args.as_deref(),
            internal_port,
            "",
        )
    };
    build_raw_launch(&build, &args, internal_port).map_err(|err| err.to_string())
}

fn http_get_body(port: u16, host_header: &str) -> Result<String, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(400))
        .map_err(|err| err.to_string())?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(900)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(400)));
    let request =
        format!("GET /v1/models HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|err| err.to_string())?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|err| err.to_string())?;
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response".to_owned())?;
    if !head
        .lines()
        .next()
        .is_some_and(|line| line.contains(" 200 "))
    {
        return Err("upstream /v1/models did not return 200".to_owned());
    }
    let body = body.trim();
    if body.is_empty() {
        return Err("empty /v1/models body".to_owned());
    }
    Ok(body.to_owned())
}

fn sha256_from_index(index: &ModelIndex, model_path: &Path) -> Option<String> {
    index
        .entry_by_path(model_path)
        .map(|entry| entry.sha256.to_ascii_lowercase())
}

fn entry_summary(entry: Option<&ModelIndexEntry>, fallback_name: &str) -> Option<ApiModelSummary> {
    entry
        .map(|entry| ApiModelSummary {
            name: entry.name.clone(),
            path: PathBuf::from(&entry.path),
            hash_short: short_hash(&entry.sha256),
        })
        .or_else(|| {
            let fallback = fallback_name.trim();
            (!fallback.is_empty()).then(|| ApiModelSummary {
                name: fallback.to_owned(),
                path: PathBuf::new(),
                hash_short: "-".to_owned(),
            })
        })
}

impl ApiRuntime {
    /// Creates the runtime, loads persistent stores, and starts background workers.
    #[must_use]
    pub(crate) fn new(
        supervisor: Supervisor,
        exe_path: Option<String>,
        gateway_port: u16,
        presets: PresetStore,
    ) -> Self {
        let profile_dir =
            basalt_platform::paths::profile_dir().unwrap_or_else(|_| PathBuf::from("profile"));
        let index_path = profile_dir.join("models.json");
        let store_path = profile_dir.join("api_models.json");
        let configs_dir =
            basalt_platform::paths::configs_dir().unwrap_or_else(|_| profile_dir.join("configs"));
        let index = ModelIndex::load_from_path(&index_path);
        let initial_store_mtime_ms = if store_path.is_file() {
            file_signature(&store_path).map(|(_, mtime_ms)| mtime_ms)
        } else {
            None
        };
        let store = ApiModelsStore::load_from_path(&store_path);
        let watcher = crate::api_models::ConfigWatcherShared::default();
        crate::api_models::spawn_config_watcher(watcher.clone(), configs_dir);

        let (index_tx, index_rx) = std::sync::mpsc::channel::<IndexJob>();
        let inner = Arc::new(RuntimeInner {
            supervisor,
            index: Mutex::new(index),
            index_path,
            store: Mutex::new(store),
            store_path,
            context: Mutex::new(LaunchContext {
                exe_path,
                presets,
                gateway_port,
            }),
            watcher,
            extra_configs: Mutex::new(BTreeSet::new()),
            lifecycle: Mutex::new(LifecycleInner::default()),
            cv: Condvar::new(),
            generation: AtomicU64::new(1),
            alias_events: Mutex::new(Vec::new()),
            index_tx: Mutex::new(index_tx),
            initial_store_mtime_ms,
            last_help_refresh_ms: AtomicU64::new(0),
            help_models_json: Mutex::new(None),
        });

        let worker_inner = Arc::clone(&inner);
        basalt_platform::spawn_thread("basalt-api-index", move || {
            index_worker(worker_inner, index_rx);
        });
        let tick_inner = Arc::clone(&inner);
        basalt_platform::spawn_thread("basalt-api-maintenance", move || {
            loop {
                std::thread::sleep(Duration::from_millis(TICK_INTERVAL_MS));
                tick_runtime(&tick_inner);
            }
        });

        Self { inner }
    }

    /// Monotonic counter bumped when background work updates aliases, rows, or help data.
    #[must_use]
    pub(crate) fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::Relaxed)
    }

    /// Updates the shell-owned launch context snapshot used by on-demand loading.
    pub(crate) fn update_context(
        &self,
        exe_path: Option<String>,
        presets: PresetStore,
        gateway_port: u16,
    ) {
        let changed = {
            let mut ctx = self.inner.context.lock();
            let changed = ctx.exe_path != exe_path
                || ctx.gateway_port != gateway_port
                || ctx.presets != presets;
            if changed {
                ctx.exe_path = exe_path;
                ctx.presets = presets;
                ctx.gateway_port = gateway_port;
            }
            changed
        };
        if changed {
            let ctx = self.inner.context.lock().clone();
            let extra = self.inner.extra_configs.lock().clone();
            self.inner
                .watcher
                .set_extra_paths(preset_config_paths(&ctx.presets).into_iter().chain(extra));
        }
    }

    /// Adds (or replaces) a single config file outside profile/configs that should be watched.
    pub(crate) fn set_active_config(&self, path: Option<PathBuf>) {
        let mut extra = self.inner.extra_configs.lock();
        let mut set = BTreeSet::new();
        if let Some(path) = path {
            set.insert(path);
        }
        if *extra == set {
            return;
        }
        *extra = set;
        let extra_snapshot = extra.clone();
        drop(extra);
        let ctx = self.inner.context.lock().clone();
        self.inner.watcher.set_extra_paths(
            preset_config_paths(&ctx.presets)
                .into_iter()
                .chain(extra_snapshot),
        );
    }

    /// Enqueues background model hashing plus a config alias resync on startup.
    pub(crate) fn enqueue_startup_sync(&self, model_paths: Vec<PathBuf>) {
        if !model_paths.is_empty() {
            self.enqueue_index(model_paths);
        }
        self.enqueue_sync_configs();
    }

    /// Enqueues background hashing/indexing for model files.
    pub(crate) fn enqueue_index(&self, model_paths: Vec<PathBuf>) {
        let cleaned: Vec<PathBuf> = model_paths
            .into_iter()
            .filter(|path| path.is_file())
            .collect();
        if cleaned.is_empty() {
            return;
        }
        let _ = self
            .inner
            .index_tx
            .lock()
            .send(IndexJob::IndexPaths(cleaned));
    }

    /// Enqueues a resync of alias write-backs into all known config files.
    pub(crate) fn enqueue_sync_configs(&self) {
        let _ = self.inner.index_tx.lock().send(IndexJob::SyncConfigs);
    }

    /// Drains alias changes produced by background sync for open config editors.
    pub(crate) fn take_alias_events(&self) -> Vec<ConfigAliasChange> {
        std::mem::take(&mut *self.inner.alias_events.lock())
    }

    /// Returns the alias currently stored for a model path, when indexed and seeded.
    #[must_use]
    pub(crate) fn alias_for_model_path(&self, path: &Path) -> Option<String> {
        let hash = {
            let index = self.inner.index.lock();
            sha256_from_index(&index, path)?
        };
        let store = self.inner.store.lock();
        store.models.get(&hash).map(|entry| entry.alias.clone())
    }

    /// Returns the indexed lowercase content hash for a model path, when available.
    #[must_use]
    pub(crate) fn hash_for_model_path(&self, path: &Path) -> Option<String> {
        let index = self.inner.index.lock();
        sha256_from_index(&index, path)
    }

    /// Returns the configured idle auto-unload timeout in minutes (0 = disabled).
    #[must_use]
    pub(crate) fn idle_unload_minutes(&self) -> u32 {
        self.inner.store.lock().idle_unload_minutes
    }

    /// Updates the idle auto-unload timeout (must be one of the selectable options).
    #[expect(
        clippy::significant_drop_tightening,
        reason = "mutating and persisting the alias store share one short lock scope"
    )]
    pub(crate) fn set_idle_unload_minutes(&self, minutes: u32) -> Result<(), String> {
        if !IDLE_UNLOAD_OPTIONS.contains(&minutes) {
            return Err(format!("unsupported idle unload timeout: {minutes}"));
        }
        {
            let mut store = self.inner.store.lock();
            store.idle_unload_minutes = minutes;
            self.inner.save_store(&store)?;
        }
        self.inner.bump();
        Ok(())
    }

    /// Returns all indexed models joined with their alias state for the settings panel.
    #[must_use]
    pub(crate) fn ui_rows(&self) -> Vec<ApiModelRow> {
        let entries: Vec<ModelIndexEntry> =
            self.inner.index.lock().models.values().cloned().collect();
        let store = self.inner.store.lock().clone();
        let status = self.inner.supervisor.status();
        let (running, starting) = {
            let lc = self.inner.lifecycle.lock();
            (lc.running.clone(), lc.starting.clone())
        };
        let mut rows = Vec::with_capacity(entries.len());
        for entry in entries {
            let hash = entry.sha256.to_ascii_lowercase();
            let model_entry = store.models.get(&hash);
            let alias = model_entry
                .map(|e| e.alias.clone())
                .filter(|alias| !alias.is_empty())
                .unwrap_or_else(|| entry.name.clone());
            let is_running = matches!(status, EngineStatus::Ready { .. })
                && identity_matches(running.as_ref(), &hash, &alias);
            let is_loading = matches!(status, EngineStatus::Starting { .. })
                && identity_matches(starting.as_ref().map(|s| &s.identity), &hash, &alias);
            rows.push(ApiModelRow {
                hash: hash.clone(),
                name: entry.name.clone(),
                path: PathBuf::from(&entry.path),
                alias: alias.clone(),
                is_auto_default: store.is_default_for(&alias, &hash),
                last_success_unix_ms: model_entry.map_or(0, |e| e.last_success_unix_ms),
                is_running,
                is_loading,
            });
        }
        rows.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.path.cmp(&b.path))
        });
        rows
    }

    /// Changes a model hash alias, persists it, and writes it back into its config files.
    #[expect(
        clippy::significant_drop_tightening,
        reason = "mutating and persisting the alias store share one short lock scope"
    )]
    pub(crate) fn set_model_alias(&self, hash: &str, raw_alias: &str) -> Result<String, String> {
        let alias = validate_alias(raw_alias)?;
        let entry = {
            let index = self.inner.index.lock();
            index.entry_by_hash(hash).cloned()
        };
        let model_path = entry.as_ref().map(|e| PathBuf::from(&e.path));
        let canonical = {
            let mut store = self.inner.store.lock();
            if !store.models.contains_key(&hash.to_ascii_lowercase()) {
                let fallback = entry
                    .as_ref()
                    .map_or_else(|| "unnamed".to_owned(), |e| e.name.clone());
                store.ensure_entry(&hash.to_ascii_lowercase(), Some(&alias), &fallback);
            }
            store.set_alias(&hash.to_ascii_lowercase(), &alias)?;
            let canonical = store
                .models
                .get(&hash.to_ascii_lowercase())
                .map(|e| e.alias.clone())
                .unwrap_or(alias);
            self.inner.save_store(&store)?;
            canonical
        };
        if let Some(path) = model_path {
            self.sync_model_configs(&path, &canonical);
        }
        self.inner.bump();
        Ok(canonical)
    }

    /// Sets or clears the single auto-load default model for an alias.
    #[expect(
        clippy::significant_drop_tightening,
        reason = "mutating and persisting the alias store share one short lock scope"
    )]
    pub(crate) fn set_auto_default(&self, alias: &str, hash: Option<&str>) -> Result<(), String> {
        {
            let mut store = self.inner.store.lock();
            store.set_default(alias, hash.map(str::to_ascii_lowercase).as_deref());
            self.inner.save_store(&store)?;
        }
        self.inner.bump();
        Ok(())
    }

    /// Applies an alias edit that came from a config JSON save, reload, or external watcher event.
    pub(crate) fn apply_config_alias_event(
        &self,
        config_path: &Path,
        raw_alias: &str,
        model_path_hint: Option<&Path>,
    ) {
        let model_path = model_path_hint
            .map(Path::to_path_buf)
            .or_else(|| read_config_model_path(config_path));
        let Some(model_path) = model_path else {
            return;
        };
        let stem = model_stem(&model_path);
        let alias = match validate_alias(raw_alias) {
            Ok(alias) => alias,
            Err(_err) if raw_alias.trim().is_empty() => {
                validate_alias(&stem).unwrap_or_else(|_| "unnamed".to_owned())
            }
            Err(err) => {
                log::warn!("ignoring invalid alias in {}: {err}", config_path.display());
                self.restore_config_alias(config_path, &model_path);
                return;
            }
        };
        let hash = { sha256_from_index(&self.inner.index.lock(), &model_path) };
        let Some(hash) = hash else {
            self.enqueue_index(vec![model_path]);
            return;
        };
        let changed = {
            let mut store = self.inner.store.lock();
            if !store.models.contains_key(&hash) {
                store.ensure_entry(&hash, Some(&alias), &stem);
            }
            let before = store.models.get(&hash).map(|e| e.alias.clone());
            if before.as_deref() == Some(alias.as_str()) {
                false
            } else if let Err(err) = store.set_alias(&hash, &alias) {
                log::warn!("failed to update alias from config JSON: {err}");
                false
            } else {
                if let Err(err) = self.inner.save_store(&store) {
                    log::warn!("failed to persist api_models.json: {err}");
                }
                true
            }
        };
        let canonical = self
            .inner
            .store
            .lock()
            .models
            .get(&hash)
            .map_or_else(|| alias.clone(), |e| e.alias.clone());
        if changed {
            self.inner.bump();
        }
        self.sync_model_configs(&model_path, &canonical);
        if read_config_alias(config_path).as_deref() != Some(canonical.as_str())
            && let Err(err) = write_alias_to_config(config_path, &canonical)
        {
            log::warn!(
                "failed to normalize alias in {}: {err}",
                config_path.display()
            );
        } else {
            self.inner
                .push_alias_event(config_path.to_path_buf(), canonical);
        }
    }

    fn restore_config_alias(&self, config_path: &Path, model_path: &Path) {
        let hash = { sha256_from_index(&self.inner.index.lock(), model_path) };
        let alias = hash.and_then(|hash| {
            self.inner
                .store
                .lock()
                .models
                .get(&hash)
                .map(|e| e.alias.clone())
        });
        if let Some(alias) = alias
            && read_config_alias(config_path).as_deref() != Some(alias.as_str())
        {
            let _ = write_alias_to_config(config_path, &alias);
            self.inner
                .push_alias_event(config_path.to_path_buf(), alias);
        }
    }

    fn sync_model_configs(&self, model_path: &Path, alias: &str) {
        let candidates = self.config_candidates();
        for cfg in candidates {
            if read_config_model_path(&cfg)
                .is_none_or(|cfg_model| path_key(&cfg_model) != path_key(model_path))
            {
                continue;
            }
            match write_alias_to_config(&cfg, alias) {
                Ok(true) => self.inner.push_alias_event(cfg, alias.to_owned()),
                Ok(false) => {}
                Err(err) => log::warn!("failed to sync alias into {}: {err}", cfg.display()),
            }
        }
    }

    fn config_candidates(&self) -> BTreeSet<PathBuf> {
        let mut candidates = BTreeSet::new();
        if let Ok(configs_dir) = basalt_platform::paths::configs_dir()
            && let Ok(entries) = std::fs::read_dir(configs_dir)
        {
            for entry in entries.flatten() {
                let path = entry.path();
                if path
                    .extension()
                    .and_then(std::ffi::OsStr::to_str)
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
                {
                    candidates.insert(path);
                }
            }
        }
        let ctx = self.inner.context.lock().clone();
        candidates.extend(preset_config_paths(&ctx.presets));
        candidates.extend(self.inner.extra_configs.lock().iter().cloned());
        candidates
    }

    /// Marks the start of a manual engine launch so concurrent gateway requests see it.
    pub(crate) fn note_manual_start(
        &self,
        alias: &str,
        model_path: Option<&Path>,
        hash: Option<String>,
    ) {
        {
            let mut lc = self.inner.lifecycle.lock();
            lc.starting = Some(StartInfo {
                identity: ModelIdentity {
                    alias: alias.to_owned(),
                    model_path: model_path.map(Path::to_path_buf),
                    hash,
                },
                dispatched: true,
            });
            lc.running = None;
        }
        self.inner.cv.notify_all();
        self.inner.bump();
    }

    /// Clears a manual start marker after the supervisor refused to spawn.
    pub(crate) fn note_manual_start_failed(&self) {
        self.inner.lifecycle.lock().starting = None;
        self.inner.cv.notify_all();
        self.inner.bump();
    }

    /// Clears lifecycle state after an explicit stop.
    pub(crate) fn note_stopped(&self) {
        {
            let mut lc = self.inner.lifecycle.lock();
            lc.starting = None;
            lc.running = None;
            lc.last_activity_unix_ms = 0;
        }
        self.inner.cv.notify_all();
        self.inner.bump();
    }

    /// Requests an asynchronous refresh of the upstream /v1/models body used by the help panel.
    pub(crate) fn spawn_help_refresh(&self) {
        let EngineStatus::Ready { port, .. } = self.inner.supervisor.status() else {
            return;
        };
        let inner = Arc::clone(&self.inner);
        basalt_platform::spawn_thread("basalt-api-help", move || {
            let host_header = format!("127.0.0.1:{port}");
            if let Ok(body) = http_get_body(port, &host_header) {
                *inner.help_models_json.lock() = Some((port, body));
                inner.bump();
            }
        });
    }

    /// Builds the API models explanation snapshot without blocking on upstream I/O.
    #[must_use]
    #[expect(
        clippy::too_many_lines,
        reason = "assembles the full help snapshot from index, alias, preset, and engine state"
    )]
    pub(crate) fn help_snapshot(&self) -> ApiHelpSnapshot {
        let entries = self.inner.index.lock().clone();
        let store = self.inner.store.lock().clone();
        let ctx = self.inner.context.lock().clone();
        let status = self.inner.supervisor.status();
        let (running, starting) = {
            let lc = self.inner.lifecycle.lock();
            (lc.running.clone(), lc.starting.clone())
        };
        let enabled_aliases = self.enabled_aliases();
        let state_label = match &status {
            EngineStatus::Idle => "Idle",
            EngineStatus::Starting { .. } => "Starting",
            EngineStatus::Ready { .. } => "Ready",
            EngineStatus::Failed { .. } => "Failed",
        }
        .to_owned();
        let models_json = match &status {
            EngineStatus::Ready { port, .. } => self
                .inner
                .help_models_json
                .lock()
                .as_ref()
                .filter(|(cached_port, _)| cached_port == port)
                .map(|(_, body)| body.clone()),
            EngineStatus::Starting { model_name, .. } => {
                let alias = starting
                    .as_ref()
                    .map_or_else(|| model_name.clone(), |s| s.identity.alias.clone());
                Some(static_models_json(&[alias]))
            }
            EngineStatus::Idle | EngineStatus::Failed { .. } => {
                Some(static_models_json(&enabled_aliases))
            }
        };

        let mut alias_names: BTreeMap<String, String> = BTreeMap::new();
        for entry in store.models.values() {
            if !entry.alias.is_empty() {
                alias_names
                    .entry(entry.alias.to_ascii_lowercase())
                    .or_insert_with(|| entry.alias.clone());
            }
        }
        for alias in store.auto_load_defaults.keys() {
            alias_names
                .entry(alias.to_ascii_lowercase())
                .or_insert_with(|| alias.clone());
        }

        let mut aliases = Vec::new();
        for alias in alias_names.values() {
            let default_hash = store
                .auto_load_defaults
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(alias))
                .map(|(_, hash)| hash.to_ascii_lowercase());
            let default_entry = default_hash
                .as_deref()
                .and_then(|hash| entries.entry_by_hash(hash));
            let default_model = default_entry.map(|entry| ApiModelSummary {
                name: entry.name.clone(),
                path: PathBuf::from(&entry.path),
                hash_short: short_hash(&entry.sha256),
            });
            let default_config = default_entry.map_or_else(String::new, |entry| {
                describe_model_launch(&ctx, Path::new(&entry.path))
            });

            let actual_identity = match &status {
                EngineStatus::Ready { model_name, .. } => running.clone().or_else(|| {
                    Some(ModelIdentity {
                        alias: model_name.clone(),
                        model_path: None,
                        hash: None,
                    })
                }),
                EngineStatus::Starting { model_name, .. } => {
                    starting.as_ref().map(|s| s.identity.clone()).or_else(|| {
                        Some(ModelIdentity {
                            alias: model_name.clone(),
                            model_path: None,
                            hash: None,
                        })
                    })
                }
                EngineStatus::Idle | EngineStatus::Failed { .. } => None,
            };
            let mut actual_model = None;
            let mut actual_config = String::new();
            let mut actual_state = "Idle".to_owned();
            if let Some(identity) = actual_identity
                && identity.alias.eq_ignore_ascii_case(alias)
            {
                actual_state = if matches!(status, EngineStatus::Ready { .. }) {
                    "Ready".to_owned()
                } else {
                    "Starting".to_owned()
                };
                let actual_entry = identity
                    .hash
                    .as_deref()
                    .and_then(|hash| entries.entry_by_hash(hash))
                    .or_else(|| {
                        identity.model_path.as_deref().and_then(|path| {
                            let key = path_key(path);
                            entries.models.get(&key)
                        })
                    });
                actual_model = entry_summary(actual_entry, &identity.alias);
                if let Some(entry) = actual_entry {
                    actual_config = describe_model_launch(&ctx, Path::new(&entry.path));
                    if default_hash
                        .as_deref()
                        .is_some_and(|hash| !hash.eq_ignore_ascii_case(&entry.sha256))
                    {
                        actual_config = format!("{actual_config} (differs from default model)");
                    }
                }
            }
            aliases.push(ApiHelpAliasRow {
                alias: alias.clone(),
                default_model,
                default_config,
                actual_state,
                actual_model,
                actual_config,
            });
        }

        ApiHelpSnapshot {
            state_label,
            models_json,
            aliases,
        }
    }

    fn enabled_aliases(&self) -> Vec<String> {
        let store = self.inner.store.lock().clone();
        let index = self.inner.index.lock().clone();
        let mut out: Vec<String> = store
            .auto_load_defaults
            .iter()
            .filter(|(alias, hash)| !alias.trim().is_empty() && index.entry_by_hash(hash).is_some())
            .map(|(alias, _)| alias.clone())
            .collect();
        out.sort_by_key(|alias| alias.to_ascii_lowercase());
        out.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        out
    }

    fn running_identity_fallback(&self, model_name: &str) -> ModelIdentity {
        let lc = self.inner.lifecycle.lock();
        lc.running.clone().unwrap_or_else(|| ModelIdentity {
            alias: model_name.to_owned(),
            model_path: None,
            hash: None,
        })
    }

    /// Blocks until the requested alias can serve chat, auto-loading its default when idle.
    #[expect(
        clippy::too_many_lines,
        clippy::significant_drop_tightening,
        reason = "single-flight loading state machine holds lifecycle locks across short rechecks"
    )]
    pub(crate) fn ensure_chat_ready(&self, requested: &str) -> Result<ReadyTarget, AutoLoadError> {
        if requested.trim().is_empty() {
            return Err(AutoLoadError::ModelRequired {
                available: self.available_aliases(),
            });
        }
        let deadline = Instant::now() + Duration::from_secs(AUTO_LOAD_TIMEOUT_SECS);
        loop {
            let status = self.inner.supervisor.status();
            match status {
                EngineStatus::Ready { port, model_name } => {
                    let running = self.running_identity_fallback(&model_name);
                    if running.alias.eq_ignore_ascii_case(requested) {
                        return Ok(ReadyTarget {
                            port,
                            model_name: running.alias,
                        });
                    }
                    return Err(AutoLoadError::Conflict {
                        message: format!(
                            "model '{}' is not loaded; running model is '{}'; hot-switching is not supported",
                            requested, running.alias
                        ),
                    });
                }
                EngineStatus::Starting { model_name, .. } => {
                    let starting_alias = {
                        let lc = self.inner.lifecycle.lock();
                        lc.starting
                            .as_ref()
                            .map_or_else(|| model_name.clone(), |s| s.identity.alias.clone())
                    };
                    if !starting_alias.eq_ignore_ascii_case(requested) {
                        return Err(AutoLoadError::Conflict {
                            message: format!(
                                "model '{}' is currently loading; retry after it becomes ready before requesting '{}'",
                                starting_alias, requested
                            ),
                        });
                    }
                    return self.wait_for_load(requested, deadline, false);
                }
                EngineStatus::Idle | EngineStatus::Failed { .. } => {
                    let resolution = { self.inner.store.lock().resolve_alias(requested) };
                    let (alias, hash) = match resolution {
                        AliasResolution::AutoLoad { alias, hash } => {
                            (alias, hash.to_ascii_lowercase())
                        }
                        AliasResolution::NotEnabled { .. } | AliasResolution::Unknown => {
                            return Err(AutoLoadError::UnknownModel {
                                requested: requested.to_owned(),
                                available: self.available_aliases(),
                            });
                        }
                    };

                    let start_decision: Option<(ModelIdentity, Option<String>)> = {
                        let mut lc = self.inner.lifecycle.lock();
                        if let Some(existing) = &lc.starting {
                            let other = existing.identity.alias.clone();
                            drop(lc);
                            if other.eq_ignore_ascii_case(&alias) {
                                return self.wait_for_load(&alias, deadline, false);
                            }
                            return Err(AutoLoadError::Conflict {
                                message: format!(
                                    "model '{}' is currently loading; retry after it becomes ready before requesting '{}'",
                                    other, requested
                                ),
                            });
                        }
                        let current_status = self.inner.supervisor.status();
                        if !matches!(
                            current_status,
                            EngineStatus::Idle | EngineStatus::Failed { .. }
                        ) {
                            drop(lc);
                            continue;
                        }
                        let entry = {
                            let index = self.inner.index.lock();
                            index.entry_by_hash(&hash).cloned()
                        };
                        let Some(entry) = entry else {
                            drop(lc);
                            return Err(AutoLoadError::LaunchFailed {
                                alias,
                                message: "model file is not indexed yet; rescan models and retry"
                                    .to_owned(),
                            });
                        };
                        let model_path = PathBuf::from(&entry.path);
                        if !model_path.is_file() {
                            drop(lc);
                            return Err(AutoLoadError::LaunchFailed {
                                alias,
                                message: format!("model file not found: {}", model_path.display()),
                            });
                        }
                        let identity = ModelIdentity {
                            alias: alias.clone(),
                            model_path: Some(model_path),
                            hash: Some(hash.clone()),
                        };
                        lc.starting = Some(StartInfo {
                            identity: identity.clone(),
                            dispatched: false,
                        });
                        Some((identity, None))
                    };
                    if let Some((identity, _)) = start_decision {
                        let Some(model_path) = identity.model_path else {
                            return Err(AutoLoadError::LaunchFailed {
                                alias,
                                message: "model path is missing".to_owned(),
                            });
                        };
                        let launch_result = {
                            let ctx = self.inner.context.lock().clone();
                            plan_auto_launch(&ctx, &alias, &hash, &model_path).and_then(|spec| {
                                self.inner
                                    .supervisor
                                    .start(alias.clone(), &spec)
                                    .map_err(|err| err.to_string())
                            })
                        };
                        if let Err(message) = launch_result {
                            let mut lc = self.inner.lifecycle.lock();
                            if lc
                                .starting
                                .as_ref()
                                .is_some_and(|s| s.identity.alias.eq_ignore_ascii_case(&alias))
                            {
                                lc.starting = None;
                            }
                            drop(lc);
                            self.inner.cv.notify_all();
                            self.inner.bump();
                            return Err(AutoLoadError::LaunchFailed { alias, message });
                        }
                        {
                            let mut lc = self.inner.lifecycle.lock();
                            if let Some(starting) = lc.starting.as_mut()
                                && starting.identity.alias.eq_ignore_ascii_case(&alias)
                            {
                                starting.dispatched = true;
                            }
                        }
                        self.inner.cv.notify_all();
                        self.inner.bump();
                        return self.wait_for_load(&alias, deadline, true);
                    }
                }
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        clippy::significant_drop_tightening,
        reason = "waits on engine status transitions while holding lifecycle locks across polls"
    )]
    fn wait_for_load(
        &self,
        requested: &str,
        deadline: Instant,
        owns_start: bool,
    ) -> Result<ReadyTarget, AutoLoadError> {
        loop {
            let status = self.inner.supervisor.status();
            match status {
                EngineStatus::Ready { port, model_name } => {
                    let running_alias = {
                        let mut lc = self.inner.lifecycle.lock();
                        let was_ready = lc.running.is_some();
                        let identity = if let Some(starting) = lc.starting.take() {
                            starting.identity
                        } else if let Some(running) = lc.running.clone() {
                            running
                        } else {
                            ModelIdentity {
                                alias: model_name,
                                model_path: None,
                                hash: None,
                            }
                        };
                        let running_alias = identity.alias.clone();
                        lc.running = Some(identity);
                        if !was_ready {
                            lc.last_activity_unix_ms = now_unix_ms();
                        }
                        self.inner.cv.notify_all();
                        running_alias
                    };
                    if running_alias.eq_ignore_ascii_case(requested) {
                        return Ok(ReadyTarget {
                            port,
                            model_name: running_alias,
                        });
                    }
                    return Err(AutoLoadError::Conflict {
                        message: format!(
                            "model '{}' is not loaded; running model is '{}'; hot-switching is not supported",
                            requested, running_alias
                        ),
                    });
                }
                EngineStatus::Failed { message, .. } => {
                    let pending_dispatch = {
                        let lc = self.inner.lifecycle.lock();
                        lc.starting.as_ref().is_some_and(|s| {
                            s.identity.alias.eq_ignore_ascii_case(requested) && !s.dispatched
                        })
                    };
                    if pending_dispatch {
                        if Instant::now() >= deadline {
                            return Err(AutoLoadError::Timeout {
                                alias: requested.to_owned(),
                                timeout_secs: AUTO_LOAD_TIMEOUT_SECS,
                            });
                        }
                        self.wait_tick();
                        continue;
                    }
                    {
                        let mut lc = self.inner.lifecycle.lock();
                        if lc
                            .starting
                            .as_ref()
                            .is_some_and(|s| s.identity.alias.eq_ignore_ascii_case(requested))
                        {
                            lc.starting = None;
                        }
                        lc.running = None;
                    }
                    self.inner.cv.notify_all();
                    self.inner.bump();
                    return Err(AutoLoadError::LaunchFailed {
                        alias: requested.to_owned(),
                        message,
                    });
                }
                EngineStatus::Idle => {
                    let (pending_dispatch, failed_attempt, other_loading) = {
                        let mut lc = self.inner.lifecycle.lock();
                        let same_attempt = lc
                            .starting
                            .as_ref()
                            .is_some_and(|s| s.identity.alias.eq_ignore_ascii_case(requested));
                        if same_attempt {
                            let dispatched = lc.starting.as_ref().is_some_and(|s| s.dispatched);
                            if dispatched {
                                lc.starting = None;
                                lc.running = None;
                                (false, true, None)
                            } else {
                                (true, false, None)
                            }
                        } else {
                            let other = lc.starting.as_ref().map(|s| s.identity.alias.clone());
                            lc.running = None;
                            (false, false, other)
                        }
                    };
                    if failed_attempt {
                        self.inner.cv.notify_all();
                        self.inner.bump();
                        return Err(AutoLoadError::LaunchFailed {
                            alias: requested.to_owned(),
                            message: "engine stopped before the model became ready".to_owned(),
                        });
                    }
                    if let Some(other) = other_loading {
                        return Err(AutoLoadError::Conflict {
                            message: format!(
                                "model '{}' is currently loading; retry after it becomes ready before requesting '{}'",
                                other, requested
                            ),
                        });
                    }
                    if !pending_dispatch {
                        // Another attempt may be starting right now; re-evaluate from the top.
                        let status_now = self.inner.supervisor.status();
                        if matches!(status_now, EngineStatus::Starting { .. }) {
                            continue;
                        }
                    }
                    if Instant::now() >= deadline {
                        return Err(AutoLoadError::Timeout {
                            alias: requested.to_owned(),
                            timeout_secs: AUTO_LOAD_TIMEOUT_SECS,
                        });
                    }
                    self.wait_tick();
                }
                EngineStatus::Starting { model_name, .. } => {
                    let (same_attempt, starting_alias) = {
                        let lc = self.inner.lifecycle.lock();
                        let alias = lc
                            .starting
                            .as_ref()
                            .map_or_else(|| model_name.clone(), |s| s.identity.alias.clone());
                        (
                            lc.starting
                                .as_ref()
                                .is_some_and(|s| s.identity.alias.eq_ignore_ascii_case(requested))
                                || alias.eq_ignore_ascii_case(requested),
                            alias,
                        )
                    };
                    if !same_attempt {
                        return Err(AutoLoadError::Conflict {
                            message: format!(
                                "model '{}' is currently loading; retry after it becomes ready before requesting '{}'",
                                starting_alias, requested
                            ),
                        });
                    }
                    if Instant::now() >= deadline {
                        if owns_start {
                            self.inner.supervisor.stop();
                        }
                        {
                            let mut lc = self.inner.lifecycle.lock();
                            if lc
                                .starting
                                .as_ref()
                                .is_some_and(|s| s.identity.alias.eq_ignore_ascii_case(requested))
                            {
                                lc.starting = None;
                            }
                        }
                        self.inner.cv.notify_all();
                        self.inner.bump();
                        return Err(AutoLoadError::Timeout {
                            alias: requested.to_owned(),
                            timeout_secs: AUTO_LOAD_TIMEOUT_SECS,
                        });
                    }
                    let mut lc = self.inner.lifecycle.lock();
                    self.inner.cv.wait_for(&mut lc, Duration::from_millis(150));
                }
            }
        }
    }

    fn wait_tick(&self) {
        let mut lc = self.inner.lifecycle.lock();
        self.inner.cv.wait_for(&mut lc, Duration::from_millis(100));
    }

    /// Registers the start of a forwarded chat completion request.
    pub(crate) fn note_chat_started(&self) {
        self.inner.lifecycle.lock().in_flight += 1;
    }

    /// Registers a chat completion response and optionally records its success timestamp.
    pub(crate) fn note_chat_completed(
        &self,
        model_alias: Option<&str>,
        success: bool,
        unix_ms: u64,
    ) {
        let running_hash = {
            let mut lc = self.inner.lifecycle.lock();
            lc.in_flight = lc.in_flight.saturating_sub(1);
            lc.last_activity_unix_ms = unix_ms;
            lc.running
                .as_ref()
                .filter(|identity| {
                    model_alias.is_none_or(|alias| identity.alias.eq_ignore_ascii_case(alias))
                })
                .and_then(|identity| identity.hash.clone())
        };
        if !success {
            return;
        }
        let alias_for_lookup = model_alias.map(str::to_owned);
        let hash = running_hash.or_else(|| {
            let store = self.inner.store.lock();
            match alias_for_lookup
                .as_deref()
                .map(|alias| store.resolve_alias(alias))
            {
                Some(
                    AliasResolution::AutoLoad { hash, .. }
                    | AliasResolution::NotEnabled { hash, .. },
                ) => Some(hash),
                _ => None,
            }
        });
        if let Some(hash) = hash {
            let mut store = self.inner.store.lock();
            if store.mark_last_success(&hash.to_ascii_lowercase(), unix_ms)
                || store.mark_last_success(&hash, unix_ms)
            {
                if let Err(err) = self.inner.save_store(&store) {
                    log::warn!("failed to persist last success timestamp: {err}");
                }
                drop(store);
                self.inner.bump();
            }
        }
    }

    /// Registers a request that failed before an upstream response was observed.
    pub(crate) fn note_chat_aborted(&self) {
        let mut lc = self.inner.lifecycle.lock();
        lc.in_flight = lc.in_flight.saturating_sub(1);
    }

    /// Returns available aliases for model-list answers and missing-model errors.
    #[must_use]
    pub(crate) fn available_aliases(&self) -> Vec<String> {
        match self.inner.supervisor.status() {
            EngineStatus::Ready { model_name, .. } => {
                vec![self.running_identity_fallback(&model_name).alias]
            }
            EngineStatus::Starting { model_name, .. } => {
                let lc = self.inner.lifecycle.lock();
                vec![
                    lc.starting
                        .as_ref()
                        .map_or(model_name, |s| s.identity.alias.clone()),
                ]
            }
            EngineStatus::Idle | EngineStatus::Failed { .. } => self.enabled_aliases(),
        }
    }

    /// Decides how the gateway answers GET /v1/models for the current engine state.
    #[must_use]
    pub(crate) fn models_view_for_gateway(&self) -> ModelsView {
        match self.inner.supervisor.status() {
            EngineStatus::Ready { port, .. } => ModelsView::PassThrough { port },
            EngineStatus::Starting { model_name, .. } => {
                let alias = {
                    let lc = self.inner.lifecycle.lock();
                    lc.starting
                        .as_ref()
                        .map_or(model_name, |s| s.identity.alias.clone())
                };
                ModelsView::Static {
                    aliases: vec![alias],
                }
            }
            EngineStatus::Idle | EngineStatus::Failed { .. } => ModelsView::Static {
                aliases: self.enabled_aliases(),
            },
        }
    }

    fn tick(&self) {
        self.drain_watcher_events();
        self.observe_status();
        self.maybe_spawn_help_refresh();
        self.check_idle_unload();
    }

    fn drain_watcher_events(&self) {
        let events: Vec<ConfigFileEvent> = self.inner.watcher.take_events();
        for event in events {
            self.apply_config_alias_event(
                &event.config_path,
                &event.alias,
                event.model_path.as_deref(),
            );
        }
    }

    #[expect(
        clippy::significant_drop_tightening,
        reason = "status transition updates lifecycle state and notifies waiters after releasing"
    )]
    fn observe_status(&self) {
        let status = self.inner.supervisor.status();
        let now = now_unix_ms();
        let mut changed = false;
        {
            let mut lc = self.inner.lifecycle.lock();
            match &status {
                EngineStatus::Ready { model_name, .. } => {
                    if lc.running.is_none() {
                        let identity = lc.starting.take().map_or_else(
                            || ModelIdentity {
                                alias: model_name.clone(),
                                model_path: None,
                                hash: None,
                            },
                            |s| s.identity,
                        );
                        lc.running = Some(identity);
                        lc.last_activity_unix_ms = now;
                        changed = true;
                    }
                }
                EngineStatus::Starting { .. } => {
                    if lc.running.take().is_some() {
                        changed = true;
                    }
                }
                EngineStatus::Idle | EngineStatus::Failed { .. } => {
                    let had_running = lc.running.take().is_some();
                    let had_dispatched_start = lc.starting.as_ref().is_some_and(|s| s.dispatched);
                    if had_dispatched_start {
                        lc.starting = None;
                    }
                    if had_running || had_dispatched_start {
                        lc.last_activity_unix_ms = 0;
                        changed = true;
                        self.inner.cv.notify_all();
                    }
                }
            }
        }
        if changed {
            self.inner.bump();
        }
    }

    fn maybe_spawn_help_refresh(&self) {
        if !matches!(self.inner.supervisor.status(), EngineStatus::Ready { .. }) {
            return;
        }
        let now = now_unix_ms();
        let last = self.inner.last_help_refresh_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) >= HELP_REFRESH_INTERVAL_MS {
            self.inner
                .last_help_refresh_ms
                .store(now, Ordering::Relaxed);
            self.spawn_help_refresh();
        }
    }

    fn check_idle_unload(&self) {
        if !matches!(self.inner.supervisor.status(), EngineStatus::Ready { .. }) {
            return;
        }
        let minutes = self.inner.store.lock().idle_unload_minutes;
        if minutes == 0 {
            return;
        }
        let now = now_unix_ms();
        let should_stop = {
            let lc = self.inner.lifecycle.lock();
            lc.in_flight == 0
                && lc.last_activity_unix_ms > 0
                && now.saturating_sub(lc.last_activity_unix_ms) >= u64::from(minutes) * 60_000
        };
        if should_stop {
            log::info!("auto-unloading idle model after {minutes} minutes");
            self.inner.supervisor.stop();
            self.note_stopped();
        }
    }

    #[expect(
        clippy::significant_drop_tightening,
        reason = "indexing updates and persists the alias store under one short lock scope"
    )]
    fn index_single_path(&self, path: &Path) -> Option<ModelIndexEntry> {
        let key = path_key(path);
        let cached = {
            let index = self.inner.index.lock();
            index
                .models
                .get(&key)
                .filter(|entry| {
                    file_signature(path).is_some_and(|(size, mtime_ms)| {
                        entry.size == size && entry.mtime_ms == mtime_ms && !entry.sha256.is_empty()
                    })
                })
                .cloned()
        };
        let entry = if let Some(entry) = cached {
            entry
        } else {
            match build_index_entry(path) {
                Ok(entry) => {
                    let mut index = self.inner.index.lock();
                    index.upsert(entry.clone());
                    if let Err(err) = self.inner.save_index(&index) {
                        log::warn!("failed to save models.json: {err}");
                    }
                    drop(index);
                    self.inner.bump();
                    entry
                }
                Err(err) => {
                    log::warn!("failed to index model {}: {err}", path.display());
                    return None;
                }
            }
        };
        let hash = entry.sha256.to_ascii_lowercase();
        let seeded = {
            let mut store = self.inner.store.lock();
            if store.models.contains_key(&hash) {
                false
            } else {
                let (alias, source) = self.seed_alias(path);
                let inserted = store.ensure_entry(&hash, Some(&alias), &entry.name);
                if inserted {
                    if let Some(model_entry) = store.models.get_mut(&hash) {
                        model_entry.alias_seeded_from = source;
                    }
                    if let Err(err) = self.inner.save_store(&store) {
                        log::warn!("failed to save api_models.json: {err}");
                    }
                    true
                } else {
                    false
                }
            }
        };
        let alias = {
            let store = self.inner.store.lock();
            store
                .models
                .get(&hash)
                .map_or_else(|| entry.name.clone(), |e| e.alias.clone())
        };
        if seeded {
            self.inner.bump();
        }
        self.sync_model_configs(path, &alias);
        Some(entry)
    }

    fn seed_alias(&self, model_path: &Path) -> (String, String) {
        let stem = model_stem(model_path);
        if let Ok(params_dir) = basalt_platform::paths::params_dir() {
            let params_path = params_dir.join(format!("{stem}.launch.json"));
            if params_path.is_file()
                && let Ok(profile) = LaunchProfile::load_from_path(&params_path, &stem)
                && let Some(alias) = profile
                    .alias
                    .as_deref()
                    .and_then(|raw| validate_alias(raw).ok())
            {
                return (alias, "config".to_owned());
            }
        }
        let presets = self.inner.context.lock().presets.clone();
        if let Some(cfg) = presets
            .default_preset(model_path)
            .and_then(|preset| preset.config_path.as_deref())
            .map(PathBuf::from)
            .filter(|cfg| cfg.is_file())
            && let Some(alias) = read_config_alias(&cfg).and_then(|raw| validate_alias(&raw).ok())
        {
            return (alias, "config".to_owned());
        }
        (
            validate_alias(&stem).unwrap_or_else(|_| "unnamed".to_owned()),
            "stem".to_owned(),
        )
    }

    fn process_index_paths(&self, paths: Vec<PathBuf>) {
        let unique: BTreeSet<String> = paths.iter().map(|path| path_key(path)).collect();
        let mut seen = BTreeSet::new();
        for path in paths {
            let key = path_key(&path);
            if !unique.contains(&key) || !seen.insert(key) {
                continue;
            }
            if !path.is_file() {
                continue;
            }
            let _ = self.index_single_path(&path);
        }
    }

    fn resync_all_configs(&self) {
        let candidates = self.config_candidates();
        let mut missing_models = Vec::new();
        for cfg in &candidates {
            if let Some(model_path) = read_config_model_path(cfg) {
                let indexed = {
                    let index = self.inner.index.lock();
                    sha256_from_index(&index, &model_path).is_some()
                };
                if !indexed && model_path.is_file() {
                    missing_models.push(model_path);
                }
            }
        }
        for path in missing_models {
            let _ = self.index_single_path(&path);
        }
        let snapshot: Vec<(PathBuf, PathBuf)> = candidates
            .into_iter()
            .filter_map(|cfg| read_config_model_path(&cfg).map(|model| (cfg, model)))
            .collect();
        for (cfg, model_path) in snapshot {
            let hash = { sha256_from_index(&self.inner.index.lock(), &model_path) };
            let Some(hash) = hash else {
                continue;
            };
            let config_is_newer = self
                .inner
                .initial_store_mtime_ms
                .is_some_and(|store_mtime| {
                    file_signature(&cfg).is_some_and(|(_, cfg_mtime)| cfg_mtime > store_mtime)
                });
            if config_is_newer {
                let raw_alias = read_config_alias(&cfg).unwrap_or_default();
                let effective = if raw_alias.trim().is_empty() {
                    validate_alias(&model_stem(&model_path)).ok()
                } else {
                    validate_alias(&raw_alias).ok()
                };
                if let Some(new_alias) = effective {
                    let mut store = self.inner.store.lock();
                    let differs = store
                        .models
                        .get(&hash)
                        .is_some_and(|e| e.alias != new_alias);
                    if differs && store.set_alias(&hash, &new_alias).is_ok() {
                        if let Err(err) = self.inner.save_store(&store) {
                            log::warn!("failed to persist api_models.json: {err}");
                        }
                        drop(store);
                        self.inner.bump();
                    }
                }
            }
            let alias = self
                .inner
                .store
                .lock()
                .models
                .get(&hash)
                .map(|e| e.alias.clone());
            if let Some(alias) = alias {
                match write_alias_to_config(&cfg, &alias) {
                    Ok(true) => self.inner.push_alias_event(cfg, alias),
                    Ok(false) => {}
                    Err(err) => log::warn!(
                        "failed to sync alias on startup for {}: {err}",
                        cfg.display()
                    ),
                }
            }
        }
    }
}

fn identity_matches(identity: Option<&ModelIdentity>, hash: &str, alias: &str) -> bool {
    identity.is_some_and(|identity| {
        identity.hash.as_deref().map_or_else(
            || identity.alias.eq_ignore_ascii_case(alias),
            |running_hash| running_hash.eq_ignore_ascii_case(hash),
        )
    })
}

fn preset_config_paths(presets: &PresetStore) -> BTreeSet<PathBuf> {
    let mut paths = BTreeSet::new();
    for presets_list in presets.groups.values() {
        for preset in presets_list {
            if let Some(cfg) = preset
                .config_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                paths.insert(PathBuf::from(cfg));
            }
        }
    }
    paths
}

fn index_worker(inner: Arc<RuntimeInner>, rx: Receiver<IndexJob>) {
    while let Ok(job) = rx.recv() {
        let runtime = ApiRuntime {
            inner: Arc::clone(&inner),
        };
        match job {
            IndexJob::IndexPaths(paths) => runtime.process_index_paths(paths),
            IndexJob::SyncConfigs => runtime.resync_all_configs(),
        }
    }
}

fn tick_runtime(inner: &Arc<RuntimeInner>) {
    let runtime = ApiRuntime {
        inner: Arc::clone(inner),
    };
    runtime.tick();
}

impl ModelHost for ApiRuntime {
    fn ensure_chat_ready(&self, requested_model: &str) -> Result<ReadyTarget, AutoLoadError> {
        Self::ensure_chat_ready(self, requested_model)
    }

    fn models_view(&self) -> ModelsView {
        Self::models_view_for_gateway(self)
    }

    fn available_aliases(&self) -> Vec<String> {
        Self::available_aliases(self)
    }

    fn note_chat_started(&self) {
        Self::note_chat_started(self);
    }

    fn note_chat_completed(&self, model_alias: Option<&str>, success: bool, unix_ms: u64) {
        Self::note_chat_completed(self, model_alias, success, unix_ms);
    }

    fn note_chat_aborted(&self) {
        Self::note_chat_aborted(self);
    }
}
