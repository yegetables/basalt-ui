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
use basalt_engines::contract::{Engine, EngineBuild, EngineError, EngineId, LaunchSpec};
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

/// Minimal engine control surface used by the API model runtime.
pub(crate) trait EngineBackend: Send + Sync {
    /// Current live engine status.
    fn status(&self) -> EngineStatus;

    /// Spawns an engine process for `model_name`.
    fn start(&self, model_name: String, spec: &LaunchSpec) -> Result<(), EngineError>;

    /// Stops the running engine, if any.
    fn stop(&self);
}

impl EngineBackend for Supervisor {
    fn status(&self) -> EngineStatus {
        Self::status(self)
    }

    fn start(&self, model_name: String, spec: &LaunchSpec) -> Result<(), EngineError> {
        Self::start(self, model_name, spec)
    }

    fn stop(&self) {
        Self::stop(self);
    }
}

/// Filesystem locations used by the runtime, injectable for isolated tests.
#[derive(Clone, Debug)]
struct RuntimePaths {
    index_path: PathBuf,
    store_path: PathBuf,
    configs_dir: PathBuf,
    params_dir: PathBuf,
    data_dir: PathBuf,
    engines_dir: PathBuf,
}

impl RuntimePaths {
    fn from_platform() -> Self {
        let profile_dir =
            basalt_platform::paths::profile_dir().unwrap_or_else(|_| PathBuf::from("profile"));
        let configs_dir =
            basalt_platform::paths::configs_dir().unwrap_or_else(|_| profile_dir.join("configs"));
        let params_dir =
            basalt_platform::paths::params_dir().unwrap_or_else(|_| profile_dir.join("params"));
        let data_dir = basalt_platform::paths::data_dir().unwrap_or_else(|_| PathBuf::from("data"));
        let engines_dir =
            basalt_platform::paths::engines_dir().unwrap_or_else(|_| data_dir.join("engines"));
        Self {
            index_path: profile_dir.join("models.json"),
            store_path: profile_dir.join("api_models.json"),
            configs_dir,
            params_dir,
            data_dir,
            engines_dir,
        }
    }
}

/// Clock abstraction so idle-unload timing can be tested deterministically.
#[derive(Clone, Default)]
struct RuntimeClock {
    fixed_ms: Option<Arc<AtomicU64>>,
}

impl RuntimeClock {
    fn system() -> Self {
        Self::default()
    }

    #[cfg(test)]
    fn fixed(ms: u64) -> Self {
        Self {
            fixed_ms: Some(Arc::new(AtomicU64::new(ms))),
        }
    }

    fn now_ms(&self) -> u64 {
        self.fixed_ms
            .as_ref()
            .map_or_else(now_unix_ms, |value| value.load(Ordering::Relaxed))
    }

    #[cfg(test)]
    fn advance(&self, delta_ms: u64) {
        if let Some(value) = &self.fixed_ms {
            value.fetch_add(delta_ms, Ordering::Relaxed);
        }
    }
}

enum IndexJob {
    IndexPaths(Vec<PathBuf>),
    SyncConfigs,
}

struct RuntimeInner {
    engine: Arc<dyn EngineBackend>,
    index: Mutex<ModelIndex>,
    store: Mutex<ApiModelsStore>,
    paths: RuntimePaths,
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
    clock: RuntimeClock,
    auto_load_timeout: Duration,
    background_threads: bool,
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
        store.save_to_path(&self.paths.store_path)
    }

    fn save_index(&self, index: &ModelIndex) -> Result<(), String> {
        index.save_to_path(&self.paths.index_path)
    }
}

/// Shared handle used by the shell UI and the gateway model host.
#[derive(Clone)]
pub(crate) struct ApiRuntime {
    inner: Arc<RuntimeInner>,
}

/// One row shown in the API models panel on the Models page.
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

fn resolve_build(ctx: &LaunchContext, paths: &RuntimePaths) -> Option<EngineBuild> {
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
    discover_basalt_build(&paths.engines_dir, None)
}

fn describe_model_launch(ctx: &LaunchContext, paths: &RuntimePaths, model_path: &Path) -> String {
    let stem = model_stem(model_path);
    let params_path = paths.params_dir.join(format!("{stem}.launch.json"));
    if params_path.is_file() {
        return format!(".launch.json: {}", params_path.display());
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
    paths: &RuntimePaths,
    alias: &str,
    hash: &str,
    model_path: &Path,
) -> Result<LaunchSpec, String> {
    let build = resolve_build(ctx, paths).ok_or_else(|| {
        "basalt.exe not found; configure its path in Settings or place it under data/engines"
            .to_owned()
    })?;
    if !model_path.is_file() {
        return Err(format!("model file not found: {}", model_path.display()));
    }
    let internal_port = ctx.gateway_port.saturating_add(1);
    let stem = model_stem(model_path);
    let params_path = paths.params_dir.join(format!("{stem}.launch.json"));
    if params_path.is_file() {
        let mut profile =
            LaunchProfile::load_from_path(&params_path, &stem).map_err(|err| err.to_string())?;
        profile.alias = Some(alias.to_owned());
        let run_dir = paths
            .data_dir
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
        let engine: Arc<dyn EngineBackend> = Arc::new(supervisor);
        Self::with_parts(
            engine,
            exe_path,
            gateway_port,
            presets,
            RuntimePaths::from_platform(),
            RuntimeClock::system(),
            Duration::from_secs(AUTO_LOAD_TIMEOUT_SECS),
            true,
        )
    }

    fn with_parts(
        engine: Arc<dyn EngineBackend>,
        exe_path: Option<String>,
        gateway_port: u16,
        presets: PresetStore,
        paths: RuntimePaths,
        clock: RuntimeClock,
        auto_load_timeout: Duration,
        background_threads: bool,
    ) -> Self {
        let index = ModelIndex::load_from_path(&paths.index_path);
        let initial_store_mtime_ms = if paths.store_path.is_file() {
            file_signature(&paths.store_path).map(|(_, mtime_ms)| mtime_ms)
        } else {
            None
        };
        let store = ApiModelsStore::load_from_path(&paths.store_path);
        let watcher = crate::api_models::ConfigWatcherShared::default();
        if background_threads {
            crate::api_models::spawn_config_watcher(watcher.clone(), paths.configs_dir.clone());
        }

        let (index_tx, index_rx) = std::sync::mpsc::channel::<IndexJob>();
        let inner = Arc::new(RuntimeInner {
            engine,
            index: Mutex::new(index),
            store: Mutex::new(store),
            paths,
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
            clock,
            auto_load_timeout,
            background_threads,
        });

        if background_threads {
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
        } else {
            drop(index_rx);
        }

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

    /// Prunes the index/store down to the startup model library, then enqueues background
    /// model hashing plus a config alias resync.
    pub(crate) fn enqueue_startup_sync(&self, model_paths: Vec<PathBuf>) {
        self.prune_to_library(&model_paths);
        if !model_paths.is_empty() {
            self.enqueue_index(model_paths);
        }
        self.enqueue_sync_configs();
    }

    /// Drops index entries whose path is outside `library_paths`, then prunes store
    /// aliases and auto-load defaults whose hash no longer exists in the remaining
    /// index (hash comparison is case-insensitive). Persists and bumps the generation
    /// only when something changed. Synchronous so the startup config resync always
    /// observes the pruned state.
    fn prune_to_library(&self, library_paths: &[PathBuf]) {
        let library_keys: BTreeSet<String> =
            library_paths.iter().map(|path| path_key(path)).collect();
        let index_changed = {
            let mut index = self.inner.index.lock();
            index.retain_paths(&library_keys)
        };
        let live_hashes: BTreeSet<String> = {
            let index = self.inner.index.lock();
            index
                .models
                .values()
                .map(|entry| entry.sha256.to_ascii_lowercase())
                .collect()
        };
        let store_changed = {
            let mut store = self.inner.store.lock();
            store.retain_hashes(&live_hashes)
        };
        if index_changed {
            let index = self.inner.index.lock();
            if let Err(err) = self.inner.save_index(&index) {
                log::warn!("failed to save pruned models.json: {err}");
            }
        }
        if store_changed {
            let store = self.inner.store.lock();
            if let Err(err) = self.inner.save_store(&store) {
                log::warn!("failed to save pruned api_models.json: {err}");
            }
        }
        if index_changed || store_changed {
            self.inner.bump();
        }
    }

    /// Removes one model-library path from the index and, when no remaining index entry
    /// shares its content hash, from the alias store (entry plus bound auto-load
    /// defaults). Persists both files and bumps the generation so the UI refreshes.
    #[expect(
        clippy::significant_drop_tightening,
        reason = "index and store are mutated and persisted under separate short lock scopes"
    )]
    pub(crate) fn remove_library_model(&self, path: &Path) {
        let key = path_key(path);
        let removed = {
            let mut index = self.inner.index.lock();
            match index.models.remove(&key) {
                Some(entry) => {
                    let hash = entry.sha256.to_ascii_lowercase();
                    let shared = index
                        .models
                        .values()
                        .any(|other| other.sha256.eq_ignore_ascii_case(&hash));
                    Some((hash, shared))
                }
                None => None,
            }
        };
        let Some((hash, shared)) = removed else {
            return;
        };
        let mut store_changed = false;
        if !shared {
            let mut store = self.inner.store.lock();
            store_changed = store.remove_hash(&hash);
        }
        {
            let index = self.inner.index.lock();
            if let Err(err) = self.inner.save_index(&index) {
                log::warn!("failed to save models.json after library removal: {err}");
            }
        }
        if store_changed {
            let store = self.inner.store.lock();
            if let Err(err) = self.inner.save_store(&store) {
                log::warn!("failed to save api_models.json after library removal: {err}");
            }
        }
        self.inner.bump();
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

    /// Returns all indexed models joined with their alias state for the API models panel.
    #[must_use]
    pub(crate) fn ui_rows(&self) -> Vec<ApiModelRow> {
        let entries: Vec<ModelIndexEntry> =
            self.inner.index.lock().models.values().cloned().collect();
        let store = self.inner.store.lock().clone();
        let status = self.inner.engine.status();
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
        // Unindexed models (outside the model library) are ignored: config events must
        // not pull them back into the index or the store.
        let hash = { sha256_from_index(&self.inner.index.lock(), &model_path) };
        let Some(hash) = hash else {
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
        if let Ok(entries) = std::fs::read_dir(&self.inner.paths.configs_dir) {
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
        let EngineStatus::Ready { port, .. } = self.inner.engine.status() else {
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
        let status = self.inner.engine.status();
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
                describe_model_launch(&ctx, &self.inner.paths, Path::new(&entry.path))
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
                    actual_config =
                        describe_model_launch(&ctx, &self.inner.paths, Path::new(&entry.path));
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

    /// True when the alias store knows this alias, with or without an auto-load default.
    fn alias_is_known(&self, requested: &str) -> bool {
        matches!(
            self.inner.store.lock().resolve_alias(requested),
            AliasResolution::AutoLoad { .. } | AliasResolution::NotEnabled { .. }
        )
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
        let deadline = Instant::now() + self.inner.auto_load_timeout;
        loop {
            let status = self.inner.engine.status();
            match status {
                EngineStatus::Ready { port, model_name } => {
                    let running = self.running_identity_fallback(&model_name);
                    if running.alias.eq_ignore_ascii_case(requested) {
                        return Ok(ReadyTarget {
                            port,
                            model_name: running.alias,
                        });
                    }
                    // An alias the store has never seen is a 400 listing the available
                    // aliases; only a known alias may reach the hot-switch conflict.
                    if !self.alias_is_known(requested) {
                        return Err(AutoLoadError::UnknownModel {
                            requested: requested.to_owned(),
                            available: self.available_aliases(),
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
                        // Same split as the Ready arm: unknown aliases get a 400 with
                        // the loading alias listed, known ones stay a 409 conflict.
                        if !self.alias_is_known(requested) {
                            return Err(AutoLoadError::UnknownModel {
                                requested: requested.to_owned(),
                                available: self.available_aliases(),
                            });
                        }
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
                        let current_status = self.inner.engine.status();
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
                            plan_auto_launch(&ctx, &self.inner.paths, &alias, &hash, &model_path)
                                .and_then(|spec| {
                                    self.inner
                                        .engine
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
            let status = self.inner.engine.status();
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
                            lc.last_activity_unix_ms = self.inner.clock.now_ms();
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
                                timeout_secs: self.inner.auto_load_timeout.as_secs().max(1),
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
                        let status_now = self.inner.engine.status();
                        if matches!(status_now, EngineStatus::Starting { .. }) {
                            continue;
                        }
                    }
                    if Instant::now() >= deadline {
                        return Err(AutoLoadError::Timeout {
                            alias: requested.to_owned(),
                            timeout_secs: self.inner.auto_load_timeout.as_secs().max(1),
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
                            self.inner.engine.stop();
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
                            timeout_secs: self.inner.auto_load_timeout.as_secs().max(1),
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
        match self.inner.engine.status() {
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
        match self.inner.engine.status() {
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
        let status = self.inner.engine.status();
        let now = self.inner.clock.now_ms();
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
        if !self.inner.background_threads
            || !matches!(self.inner.engine.status(), EngineStatus::Ready { .. })
        {
            return;
        }
        let now = self.inner.clock.now_ms();
        let last = self.inner.last_help_refresh_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) >= HELP_REFRESH_INTERVAL_MS {
            self.inner
                .last_help_refresh_ms
                .store(now, Ordering::Relaxed);
            self.spawn_help_refresh();
        }
    }

    fn check_idle_unload(&self) {
        if !matches!(self.inner.engine.status(), EngineStatus::Ready { .. }) {
            return;
        }
        let minutes = self.inner.store.lock().idle_unload_minutes;
        if minutes == 0 {
            return;
        }
        let now = self.inner.clock.now_ms();
        let should_stop = {
            let lc = self.inner.lifecycle.lock();
            lc.in_flight == 0
                && lc.last_activity_unix_ms > 0
                && now.saturating_sub(lc.last_activity_unix_ms) >= u64::from(minutes) * 60_000
        };
        if should_stop {
            log::info!("auto-unloading idle model after {minutes} minutes");
            self.inner.engine.stop();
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
        {
            let params_path = self
                .inner
                .paths
                .params_dir
                .join(format!("{stem}.launch.json"));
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

    /// Syncs stored aliases back into config JSONs. Only models already present in the
    /// index take part; config-referenced models that were never added to the library
    /// are skipped without touching their config or the store.
    fn resync_all_configs(&self) {
        let candidates = self.config_candidates();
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_models::{ApiModelsStore, ModelIndex, build_index_entry};
    use basalt_core::launch::{DrafterMode, KvCacheType, LaunchProfile, VisionMode};
    use basalt_core::presets::PresetStore;
    use basalt_engines::contract::{EngineError, LaunchSpec};
    use basalt_gateway::{AutoLoadError, ModelsView};
    use parking_lot::Mutex;
    use tempfile::TempDir;

    #[derive(Default)]
    struct MockState {
        status: EngineStatus,
        start_calls: Vec<(String, LaunchSpec)>,
        stop_calls: u32,
        auto_ready_port: Option<u16>,
        start_error: Option<String>,
    }

    #[derive(Clone)]
    struct MockEngine {
        state: Arc<Mutex<MockState>>,
        changed: Arc<Condvar>,
    }

    impl MockEngine {
        fn new() -> Self {
            Self {
                state: Arc::new(Mutex::new(MockState::default())),
                changed: Arc::new(Condvar::new()),
            }
        }

        fn set_auto_ready(&self, port: Option<u16>) {
            self.state.lock().auto_ready_port = port;
        }

        fn set_start_error(&self, message: Option<&str>) {
            self.state.lock().start_error = message.map(str::to_owned);
        }

        fn set_status(&self, status: EngineStatus) {
            self.state.lock().status = status;
            self.changed.notify_all();
        }

        fn start_calls(&self) -> Vec<(String, LaunchSpec)> {
            self.state.lock().start_calls.clone()
        }

        fn stop_calls(&self) -> u32 {
            self.state.lock().stop_calls
        }

        fn status(&self) -> EngineStatus {
            self.state.lock().status.clone()
        }

        #[expect(
            clippy::significant_drop_tightening,
            reason = "condvar wait loop keeps the mock state guard for each poll"
        )]
        fn wait_for_start_calls(
            &self,
            count: usize,
            timeout: Duration,
        ) -> Vec<(String, LaunchSpec)> {
            let deadline = Instant::now() + timeout;
            let mut state = self.state.lock();
            loop {
                if state.start_calls.len() >= count {
                    return state.start_calls.clone();
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "timed out waiting for {count} start calls; got {}",
                    state.start_calls.len()
                );
                let _ = self.changed.wait_for(&mut state, remaining);
            }
        }
    }

    impl EngineBackend for MockEngine {
        fn status(&self) -> EngineStatus {
            Self::status(self)
        }

        fn start(&self, model_name: String, spec: &LaunchSpec) -> Result<(), EngineError> {
            let mut state = self.state.lock();
            state.start_calls.push((model_name.clone(), spec.clone()));
            if let Some(message) = state.start_error.take() {
                drop(state);
                self.changed.notify_all();
                return Err(EngineError::Incompatible(message));
            }
            if let Some(port) = state.auto_ready_port {
                state.status = EngineStatus::Ready { model_name, port };
            } else {
                state.status = EngineStatus::Starting {
                    model_name,
                    port: spec.port,
                    detail: "loading".to_owned(),
                };
            }
            drop(state);
            self.changed.notify_all();
            Ok(())
        }

        fn stop(&self) {
            let mut state = self.state.lock();
            state.stop_calls += 1;
            state.status = EngineStatus::Idle;
            drop(state);
            self.changed.notify_all();
        }
    }

    struct TestEnv {
        _dir: TempDir,
        root: PathBuf,
        profile_dir: PathBuf,
        configs_dir: PathBuf,
        params_dir: PathBuf,
        data_dir: PathBuf,
        engines_dir: PathBuf,
        exe_path: PathBuf,
        engine: MockEngine,
        clock: RuntimeClock,
        gateway_port: u16,
        timeout: Duration,
        presets: PresetStore,
        runtime: ApiRuntime,
    }

    impl TestEnv {
        fn new() -> Self {
            Self::with_options(15554, Duration::from_secs(3), 1_700_000_000_000, None)
        }

        fn immediate(port: u16) -> Self {
            Self::with_options(16000, Duration::from_secs(3), 1_700_000_000_000, Some(port))
        }

        fn with_options(
            gateway_port: u16,
            timeout: Duration,
            clock_ms: u64,
            auto_ready_port: Option<u16>,
        ) -> Self {
            let dir = TempDir::new().expect("tempdir");
            let root = dir.path().to_path_buf();
            let profile_dir = root.join("profile");
            let configs_dir = profile_dir.join("configs");
            let params_dir = profile_dir.join("params");
            let data_dir = root.join("data");
            let engines_dir = data_dir.join("engines");
            for path in [
                &profile_dir,
                &configs_dir,
                &params_dir,
                &data_dir,
                &engines_dir,
                &root.join("models"),
            ] {
                std::fs::create_dir_all(path).expect("create test dir");
            }
            let exe_path = engines_dir.join("basalt.exe");
            std::fs::write(&exe_path, b"mock").expect("write mock exe");
            let engine = MockEngine::new();
            engine.set_auto_ready(auto_ready_port);
            let clock = RuntimeClock::fixed(clock_ms);
            let presets = PresetStore::default();
            let runtime = build_runtime(
                &engine,
                &exe_path,
                gateway_port,
                &presets,
                RuntimePaths {
                    index_path: profile_dir.join("models.json"),
                    store_path: profile_dir.join("api_models.json"),
                    configs_dir: configs_dir.clone(),
                    params_dir: params_dir.clone(),
                    data_dir: data_dir.clone(),
                    engines_dir: engines_dir.clone(),
                },
                &clock,
                timeout,
            );
            Self {
                _dir: dir,
                root,
                profile_dir,
                configs_dir,
                params_dir,
                data_dir,
                engines_dir,
                exe_path,
                engine,
                clock,
                gateway_port,
                timeout,
                presets,
                runtime,
            }
        }

        fn runtime_paths(&self) -> RuntimePaths {
            RuntimePaths {
                index_path: self.profile_dir.join("models.json"),
                store_path: self.profile_dir.join("api_models.json"),
                configs_dir: self.configs_dir.clone(),
                params_dir: self.params_dir.clone(),
                data_dir: self.data_dir.clone(),
                engines_dir: self.engines_dir.clone(),
            }
        }

        fn reopen(&mut self) {
            self.runtime = build_runtime(
                &self.engine,
                &self.exe_path,
                self.gateway_port,
                &self.presets,
                self.runtime_paths(),
                &self.clock,
                self.timeout,
            );
        }

        fn sync_context(&self) {
            self.runtime.update_context(
                Some(self.exe_path.to_string_lossy().into_owned()),
                self.presets.clone(),
                self.gateway_port,
            );
        }

        fn set_presets(&mut self, presets: PresetStore) {
            self.presets = presets;
            self.sync_context();
        }

        fn update_gateway_port(&mut self, port: u16) {
            self.gateway_port = port;
            self.sync_context();
        }

        fn add_model(&self, stem: &str, bytes: &[u8]) -> PathBuf {
            let path = self.root.join("models").join(format!("{stem}.basalt"));
            std::fs::write(&path, bytes).expect("write model file");
            path
        }

        fn index(&self, paths: &[PathBuf]) {
            self.runtime.process_index_paths(paths.to_vec());
        }

        fn hash(&self, path: &Path) -> String {
            self.runtime
                .hash_for_model_path(path)
                .expect("indexed hash")
        }

        fn alias(&self, path: &Path) -> String {
            self.runtime
                .alias_for_model_path(path)
                .expect("model alias")
        }

        fn row(&self, hash: &str) -> ApiModelRow {
            self.runtime
                .ui_rows()
                .into_iter()
                .find(|row| row.hash == hash)
                .expect("ui row")
        }

        fn write_config(&self, name: &str, model: &Path, alias: &str) -> PathBuf {
            let path = self.configs_dir.join(name);
            let value = serde_json::json!({
                "version": 2,
                "custom-keep": "yes",
                "server": { "host": "127.0.0.1", "port": 9999 },
                "models": [{
                    "model": model.to_string_lossy(),
                    "alias": alias,
                    "max-context": 32768
                }]
            });
            std::fs::write(&path, serde_json::to_string_pretty(&value).expect("json"))
                .expect("write config");
            path
        }
    }

    fn build_runtime(
        engine: &MockEngine,
        exe_path: &Path,
        gateway_port: u16,
        presets: &PresetStore,
        paths: RuntimePaths,
        clock: &RuntimeClock,
        timeout: Duration,
    ) -> ApiRuntime {
        ApiRuntime::with_parts(
            Arc::new(engine.clone()) as Arc<dyn EngineBackend>,
            Some(exe_path.to_string_lossy().into_owned()),
            gateway_port,
            presets.clone(),
            paths,
            clock.clone(),
            timeout,
            false,
        )
    }

    fn contains_args(args: &[String], pair: (&str, &str)) -> bool {
        args.windows(2)
            .any(|window| window[0] == pair.0 && window[1] == pair.1)
    }

    #[test]
    fn indexing_seeds_aliases_by_precedence_and_reuses_signature_hash_cache() {
        let env = TestEnv::new();
        let model_a = env.add_model("model-a", b"aaaa");
        let model_b = env.add_model("model-b", b"bbbb");
        let model_c = env.add_model("model-c", b"cccc");
        let cfg_a = env.write_config("a.config.json", &model_a, "from-preset");
        let cfg_b = env.write_config("b.config.json", &model_b, "from-preset");

        let mut launch = LaunchProfile::new_for_model("model-a");
        launch.alias = Some("from-launch".to_owned());
        launch
            .save_to_path(&env.params_dir.join("model-a.launch.json"))
            .expect("save launch profile");

        let mut presets = PresetStore::default();
        presets
            .save_preset(&model_a, "A preset", "--threads 4")
            .expect("save a preset");
        presets
            .set_preset_config_path(&model_a, "A preset", Some(&cfg_a.to_string_lossy()))
            .expect("bind a config");
        presets
            .set_model_default(&model_a, Some("A preset"))
            .expect("default a");
        presets
            .save_preset(&model_b, "B preset", "")
            .expect("save b preset");
        presets
            .set_preset_config_path(&model_b, "B preset", Some(&cfg_b.to_string_lossy()))
            .expect("bind b config");
        presets
            .set_model_default(&model_b, Some("B preset"))
            .expect("default b");
        env_placeholder_set_presets(&env, presets);

        env.index(&[model_a.clone(), model_b.clone(), model_c.clone()]);
        let hash_a = env.hash(&model_a);
        let hash_b = env.hash(&model_b);
        let hash_c = env.hash(&model_c);
        assert_eq!(env.alias(&model_a), "from-launch");
        assert_eq!(env.alias(&model_b), "from-preset");
        assert_eq!(env.alias(&model_c), "model-c");
        {
            let store = env.runtime.inner.store.lock();
            assert_eq!(store.models[&hash_a].alias_seeded_from, "config");
            assert_eq!(store.models[&hash_b].alias_seeded_from, "config");
            assert_eq!(store.models[&hash_c].alias_seeded_from, "stem");
        }
        assert_eq!(read_config_alias(&cfg_a).as_deref(), Some("from-launch"));

        let first_updated = ModelIndex::load_from_path(&env.profile_dir.join("models.json"))
            .entry_by_path(&model_a)
            .expect("a entry")
            .updated_unix_ms;
        std::thread::sleep(Duration::from_millis(20));
        env.index(std::slice::from_ref(&model_a));
        let second_updated = ModelIndex::load_from_path(&env.profile_dir.join("models.json"))
            .entry_by_path(&model_a)
            .expect("a entry")
            .updated_unix_ms;
        assert_eq!(
            first_updated, second_updated,
            "unchanged signature must hit cache"
        );

        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&model_a, b"changed-model-bytes").expect("rewrite model");
        env.index(std::slice::from_ref(&model_a));
        let new_hash = env.hash(&model_a);
        assert_ne!(new_hash, hash_a);
        assert_eq!(env.alias(&model_a), "from-launch");
        assert_eq!(
            ModelIndex::load_from_path(&env.profile_dir.join("models.json"))
                .entry_by_path(&model_a)
                .expect("a entry")
                .sha256
                .to_ascii_lowercase(),
            new_hash
        );
    }

    fn env_placeholder_set_presets(env: &TestEnv, presets: PresetStore) {
        // Tests build runtime with disabled background threads; updating the context is synchronous.
        env.runtime.update_context(
            Some(env.exe_path.to_string_lossy().into_owned()),
            presets,
            env.gateway_port,
        );
    }

    #[test]
    fn startup_resync_adopts_newer_config_and_rewrites_stale_configs() {
        let mut env = TestEnv::new();
        let model_new = env.add_model("m-new", b"new");
        let model_old = env.add_model("m-old", b"old");
        let model_blank = env.add_model("m-blank", b"blank");
        let cfg_new = env.write_config("new.config.json", &model_new, "ignored-old");
        let cfg_old = env.write_config("old.config.json", &model_old, "config-old");
        let cfg_blank = env.write_config("blank.config.json", &model_blank, "config-blank");

        let mut index = ModelIndex::default();
        let mut store = ApiModelsStore::default();
        for (path, stem, old_alias) in [
            (&model_new, "m-new", "store-old-new"),
            (&model_old, "m-old", "store-old"),
            (&model_blank, "m-blank", "store-old-blank"),
        ] {
            let entry = build_index_entry(path).expect("index entry");
            let hash = entry.sha256.to_ascii_lowercase();
            index.upsert(entry);
            store.ensure_entry(&hash, Some(old_alias), stem);
        }
        env.runtime.inner.index.lock().clone_from(&index);
        index
            .save_to_path(&env.profile_dir.join("models.json"))
            .expect("save index");
        store
            .save_to_path(&env.profile_dir.join("api_models.json"))
            .expect("save store");

        std::thread::sleep(Duration::from_millis(70));
        env.write_config("new.config.json", &model_new, "external-new");
        env.write_config("blank.config.json", &model_blank, "");
        env.reopen();
        env.runtime.resync_all_configs();

        assert_eq!(env.alias(&model_new), "external-new");
        assert_eq!(env.alias(&model_old), "store-old");
        assert_eq!(env.alias(&model_blank), "m-blank");
        assert_eq!(read_config_alias(&cfg_new).as_deref(), Some("external-new"));
        assert_eq!(read_config_alias(&cfg_old).as_deref(), Some("store-old"));
        assert_eq!(read_config_alias(&cfg_blank).as_deref(), Some("m-blank"));
    }

    #[test]
    fn alias_sync_is_bidirectional_and_enforces_single_default_per_shared_alias() {
        let env = TestEnv::new();
        let model_a = env.add_model("model-a", b"a");
        let model_b = env.add_model("model-b", b"b");
        let cfg1 = env.write_config("a-one.config.json", &model_a, "model-a");
        let cfg2 = env.write_config("a-two.config.json", &model_a, "model-a");
        env.index(&[model_a.clone(), model_b.clone()]);
        let hash_a = env.hash(&model_a);
        let hash_b = env.hash(&model_b);
        let _ = env.runtime.take_alias_events();

        // Panel / Workbench edit writes through to every config bound to the model.
        let canonical = env
            .runtime
            .set_model_alias(&hash_a, "panel")
            .expect("panel alias");
        assert_eq!(canonical, "panel");
        assert_eq!(env.alias(&model_a), "panel");
        assert_eq!(read_config_alias(&cfg1).as_deref(), Some("panel"));
        assert_eq!(read_config_alias(&cfg2).as_deref(), Some("panel"));
        let events = env.runtime.take_alias_events();
        assert!(
            events
                .iter()
                .any(|event| event.config_path == cfg1 && event.alias == "panel")
        );
        assert!(
            events
                .iter()
                .any(|event| event.config_path == cfg2 && event.alias == "panel")
        );
        let config_value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg1).expect("read config"))
                .expect("config json");
        assert_eq!(config_value["custom-keep"], "yes");

        // External JSON edit (watcher event) is treated as the latest edit.
        env.write_config("a-one.config.json", &model_a, "external");
        env.runtime
            .apply_config_alias_event(&cfg1, "external", None);
        assert_eq!(env.alias(&model_a), "external");
        assert_eq!(read_config_alias(&cfg2).as_deref(), Some("external"));

        // Blank alias falls back to the model filename stem and normalizes the JSON.
        env.write_config("a-one.config.json", &model_a, "");
        env.runtime.apply_config_alias_event(&cfg1, "", None);
        assert_eq!(env.alias(&model_a), "model-a");
        assert_eq!(read_config_alias(&cfg1).as_deref(), Some("model-a"));
        assert_eq!(read_config_alias(&cfg2).as_deref(), Some("model-a"));

        // Invalid alias is rejected and the previous alias is restored into JSON.
        let bad = serde_json::json!({
            "version": 2,
            "models": [{ "model": model_a.to_string_lossy(), "alias": "bad\"quote" }]
        });
        std::fs::write(&cfg1, bad.to_string()).expect("write invalid config");
        env.runtime
            .apply_config_alias_event(&cfg1, "bad\"quote", None);
        assert_eq!(env.alias(&model_a), "model-a");
        assert_eq!(read_config_alias(&cfg1).as_deref(), Some("model-a"));

        // Multiple models may share one alias, but only one default model per alias.
        env.runtime
            .set_model_alias(&hash_a, "shared")
            .expect("a shared");
        env.runtime
            .set_model_alias(&hash_b, "shared")
            .expect("b shared");
        env.runtime
            .set_auto_default("shared", Some(&hash_a))
            .expect("default a");
        assert!(env.row(&hash_a).is_auto_default);
        assert!(!env.row(&hash_b).is_auto_default);
        env.runtime
            .set_auto_default("shared", Some(&hash_b))
            .expect("default b");
        assert!(!env.row(&hash_a).is_auto_default);
        assert!(env.row(&hash_b).is_auto_default);

        env.runtime
            .set_model_alias(&hash_a, "renamed")
            .expect("rename a");
        assert!(env.row(&hash_b).is_auto_default);
        env.runtime
            .set_model_alias(&hash_b, "renamed")
            .expect("rename b");
        assert!(env.row(&hash_b).is_auto_default);
        assert!(!env.row(&hash_a).is_auto_default);
        env.runtime
            .set_auto_default("renamed", None)
            .expect("clear default");
        assert!(!env.row(&hash_b).is_auto_default);

        let persisted = ApiModelsStore::load_from_path(&env.profile_dir.join("api_models.json"));
        assert_eq!(persisted.models[&hash_b].alias, "renamed");
        assert!(persisted.auto_load_defaults.is_empty());
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "verifies three launch config sources plus help descriptions"
    )]
    fn auto_load_uses_launch_json_then_preset_config_then_auto_default_for_current_port() {
        let mut env = TestEnv::immediate(18001);
        let model_a = env.add_model("model-a", b"aaaa");
        let model_b = env.add_model("model-b", b"bbbb");
        let model_c = env.add_model("model-c", b"cccc");

        let mut launch = LaunchProfile::new_for_model("model-a");
        launch.alias = Some("launch-alias".to_owned());
        launch.max_context = Some(131_072);
        launch.kv_cache = KvCacheType::Int8;
        launch.drafter = DrafterMode::Mtp;
        launch.vision = VisionMode::Dynamic;
        launch.fit_max_tokens = true;
        launch.extra_args = vec!["--request-lines".to_owned()];
        launch
            .save_to_path(&env.params_dir.join("model-a.launch.json"))
            .expect("save launch profile");

        let cfg_b = env.write_config("qwen.config.json", &model_c, "config-old");
        let mut presets = PresetStore::default();
        presets
            .save_preset(&model_b, "Fast", "--threads 8 --alias cli-alias")
            .expect("save preset");
        presets
            .set_preset_config_path(&model_b, "Fast", Some(&cfg_b.to_string_lossy()))
            .expect("bind config");
        presets
            .set_model_default(&model_b, Some("Fast"))
            .expect("default preset");
        env.set_presets(presets);

        env.index(&[model_a.clone(), model_b.clone(), model_c.clone()]);
        let hash_a = env.hash(&model_a);
        let hash_b = env.hash(&model_b);
        let hash_c = env.hash(&model_c);
        env.runtime
            .set_model_alias(&hash_a, "api-a")
            .expect("alias a");
        env.runtime
            .set_model_alias(&hash_b, "api-b")
            .expect("alias b");
        env.runtime
            .set_model_alias(&hash_c, "api-c")
            .expect("alias c");
        env.runtime
            .set_auto_default("api-a", Some(&hash_a))
            .expect("default a");
        env.runtime
            .set_auto_default("api-b", Some(&hash_b))
            .expect("default b");
        env.runtime
            .set_auto_default("api-c", Some(&hash_c))
            .expect("default c");

        // 1) .launch.json has priority and overrides the panel alias into the generated config.
        let ready = env.runtime.ensure_chat_ready("API-A").expect("load a");
        assert_eq!(ready.model_name, "api-a");
        assert_eq!(ready.port, 18_001);
        let calls = env.engine.start_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "api-a");
        assert_eq!(calls[0].1.port, 16_001);
        let run_config = env
            .data_dir
            .join("run")
            .join("api-models")
            .join(short_hash(&hash_a))
            .join("basalt_config.json");
        assert_eq!(calls[0].1.args[0], "serve");
        assert_eq!(calls[0].1.args[1], "--config");
        assert_eq!(Path::new(&calls[0].1.args[2]), run_config);
        assert!(calls[0].1.args.contains(&"--request-lines".to_owned()));
        let generated: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&run_config).expect("run config"))
                .expect("run config json");
        assert_eq!(generated["server"]["port"], 16_001);
        assert_eq!(generated["models"][0]["alias"], "api-a");
        assert_eq!(
            generated["models"][0]["model"],
            model_a.to_string_lossy().as_ref()
        );
        assert_eq!(generated["models"][0]["max-context"], 131_072);
        assert_eq!(generated["models"][0]["kv"], "int8");
        assert_eq!(generated["models"][0]["drafter"], "mtp");
        assert_eq!(generated["models"][0]["vision"], "dynamic");
        assert_eq!(generated["models"][0]["fit-max-tokens"], true);

        // 2) Default preset config path: config gets model + panel alias sync, CLI port is
        // regenerated for the current gateway port, and non-config fields are preserved.
        env.engine.set_status(EngineStatus::Idle);
        env.runtime.note_stopped();
        env.update_gateway_port(16_010);
        let ready = env.runtime.ensure_chat_ready("api-b").expect("load b");
        assert_eq!(ready.port, 18_001);
        let calls = env.engine.start_calls();
        assert_eq!(calls.len(), 2);
        let spec_b = &calls[1].1;
        assert_eq!(calls[1].0, "api-b");
        assert_eq!(spec_b.port, 16_011);
        assert_eq!(spec_b.args[0], "serve");
        assert_eq!(spec_b.args[1], "--config");
        assert_eq!(Path::new(&spec_b.args[2]), cfg_b.as_path());
        assert!(contains_args(&spec_b.args, ("--host", "127.0.0.1")));
        assert!(contains_args(&spec_b.args, ("--port", "16011")));
        assert!(contains_args(&spec_b.args, ("--threads", "8")));
        assert!(
            !spec_b
                .args
                .iter()
                .any(|arg| arg == "cli-alias" || arg == "--alias")
        );
        let synced: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg_b).expect("sync cfg"))
                .expect("sync cfg json");
        assert_eq!(synced["custom-keep"], "yes");
        assert_eq!(
            synced["models"][0]["model"],
            model_b.to_string_lossy().as_ref()
        );
        assert_eq!(synced["models"][0]["alias"], "api-b");

        // 3) No launch profile and no preset: generated serve --model default on current port.
        env.engine.set_status(EngineStatus::Idle);
        env.runtime.note_stopped();
        let ready = env.runtime.ensure_chat_ready("api-c").expect("load c");
        assert_eq!(ready.port, 18_001);
        let calls = env.engine.start_calls();
        assert_eq!(calls.len(), 3);
        let spec_c = &calls[2].1;
        assert_eq!(calls[2].0, "api-c");
        assert_eq!(spec_c.port, 16_011);
        let model_c_str = model_c.to_string_lossy().into_owned();
        assert_eq!(
            spec_c.args,
            vec![
                "serve".to_owned(),
                "--model".to_owned(),
                model_c_str,
                "--host".to_owned(),
                "127.0.0.1".to_owned(),
                "--port".to_owned(),
                "16011".to_owned(),
            ]
        );

        // Help snapshot describes each alias's launch config source.
        env.engine.set_status(EngineStatus::Idle);
        env.runtime.note_stopped();
        env.runtime.tick();
        let snapshot = env.runtime.help_snapshot();
        let row_a = snapshot
            .aliases
            .iter()
            .find(|row| row.alias == "api-a")
            .expect("alias a row");
        assert!(row_a.default_config.contains(".launch.json:"));
        let row_b = snapshot
            .aliases
            .iter()
            .find(|row| row.alias == "api-b")
            .expect("alias b row");
        assert!(row_b.default_config.contains("preset \"Fast\" -> config"));
        let row_c = snapshot
            .aliases
            .iter()
            .find(|row| row.alias == "api-c")
            .expect("alias c row");
        assert!(
            row_c
                .default_config
                .contains("auto default -> serve --model")
        );
    }

    #[test]
    fn concurrent_auto_load_is_single_flight_and_conflicts_while_other_alias_loads() {
        let env = TestEnv::new();
        let alpha = env.add_model("alpha", b"alpha");
        let beta = env.add_model("beta", b"beta");
        env.index(&[alpha.clone(), beta.clone()]);
        let hash_alpha = env.hash(&alpha);
        let hash_beta = env.hash(&beta);
        env.runtime
            .set_model_alias(&hash_alpha, "alpha")
            .expect("alias alpha");
        env.runtime
            .set_model_alias(&hash_beta, "beta")
            .expect("alias beta");
        env.runtime
            .set_auto_default("alpha", Some(&hash_alpha))
            .expect("default alpha");
        env.runtime
            .set_auto_default("beta", Some(&hash_beta))
            .expect("default beta");

        let runtime1 = env.runtime.clone();
        let first = std::thread::spawn(move || runtime1.ensure_chat_ready("alpha"));
        let calls = env.engine.wait_for_start_calls(1, Duration::from_secs(2));
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "alpha");
        assert_eq!(calls[0].1.port, 15_555);

        let runtime2 = env.runtime.clone();
        let second = std::thread::spawn(move || runtime2.ensure_chat_ready("ALPHA"));
        std::thread::sleep(Duration::from_millis(40));

        let conflict = env
            .runtime
            .ensure_chat_ready("beta")
            .expect_err("different alias must conflict while starting");
        assert!(matches!(conflict, AutoLoadError::Conflict { .. }));
        assert_eq!(conflict.status().as_u16(), 409);
        assert_eq!(conflict.kind(), "model_conflict");
        assert!(conflict.message().contains("alpha"));
        assert_eq!(env.engine.start_calls().len(), 1, "no second engine start");

        env.engine.set_status(EngineStatus::Ready {
            port: 19_001,
            model_name: "alpha".to_owned(),
        });
        env.runtime.inner.cv.notify_all();
        let first_result = first.join().expect("join first").expect("first ready");
        let second_result = second.join().expect("join second").expect("second ready");
        for result in [first_result, second_result] {
            assert_eq!(result.port, 19_001);
            assert_eq!(result.model_name, "alpha");
        }
        assert_eq!(env.engine.start_calls().len(), 1, "single flight");
        assert_eq!(env.engine.stop_calls(), 0);
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "covers timeout, backend error, engine exit, and missing model failures"
    )]
    fn auto_load_timeout_launch_failure_and_engine_failure_clear_state() {
        // Timeout path: stop the stuck engine, clear starting state, and allow a later retry.
        let env =
            TestEnv::with_options(15_600, Duration::from_millis(150), 1_700_000_000_000, None);
        let model = env.add_model("timeout-model", b"timeout");
        env.index(std::slice::from_ref(&model));
        let hash = env.hash(&model);
        env.runtime.set_model_alias(&hash, "slow").expect("alias");
        env.runtime
            .set_auto_default("slow", Some(&hash))
            .expect("default");
        let error = env.runtime.ensure_chat_ready("slow").expect_err("timeout");
        match &error {
            AutoLoadError::Timeout {
                alias,
                timeout_secs,
            } => {
                assert_eq!(alias, "slow");
                assert_eq!(*timeout_secs, 1);
            }
            other => panic!("expected timeout, got {other:?}"),
        }
        assert_eq!(error.status().as_u16(), 503);
        assert_eq!(error.kind(), "model_load_timeout");
        assert!(error.message().contains("timed out after 1s"));
        assert_eq!(env.engine.stop_calls(), 1);
        assert!(matches!(env.engine.status(), EngineStatus::Idle));
        assert!(env.runtime.inner.lifecycle.lock().starting.is_none());
        env.engine.set_auto_ready(Some(19_002));
        let ready = env
            .runtime
            .ensure_chat_ready("slow")
            .expect("retry after timeout");
        assert_eq!(ready.port, 19_002);
        assert_eq!(env.engine.start_calls().len(), 2);

        // Launch failure path from the engine backend.
        env.engine.set_status(EngineStatus::Idle);
        env.runtime.note_stopped();
        env.engine.set_start_error(Some("spawn exploded"));
        let error = env
            .runtime
            .ensure_chat_ready("slow")
            .expect_err("launch failure");
        match &error {
            AutoLoadError::LaunchFailed { alias, message } => {
                assert_eq!(alias, "slow");
                assert!(message.contains("spawn exploded"));
            }
            other => panic!("expected launch failure, got {other:?}"),
        }
        assert_eq!(error.status().as_u16(), 502);
        assert_eq!(error.kind(), "model_load_failed");
        assert!(env.runtime.inner.lifecycle.lock().starting.is_none());
        env.engine.set_auto_ready(Some(19_003));
        assert_eq!(
            env.runtime
                .ensure_chat_ready("slow")
                .expect("retry after launch error")
                .port,
            19_003
        );

        // Engine exits with Failed while a request is waiting.
        env.engine.set_status(EngineStatus::Idle);
        env.runtime.note_stopped();
        env.engine.set_auto_ready(None);
        let wait_runtime = env.runtime.clone();
        let waiter = std::thread::spawn(move || wait_runtime.ensure_chat_ready("slow"));
        env.engine.wait_for_start_calls(5, Duration::from_secs(2));
        env.engine.set_status(EngineStatus::Failed {
            message: "weights corrupt".to_owned(),
            exit_code: Some(1),
        });
        env.runtime.inner.cv.notify_all();
        let error = waiter
            .join()
            .expect("join waiter")
            .expect_err("engine failed");
        match &error {
            AutoLoadError::LaunchFailed { alias, message } => {
                assert_eq!(alias, "slow");
                assert_eq!(message, "weights corrupt");
            }
            other => panic!("expected launch failure, got {other:?}"),
        }
        assert_eq!(error.status().as_u16(), 502);
        assert!(env.runtime.inner.lifecycle.lock().starting.is_none());

        // Missing model file and missing index entry fail clearly without starting anything.
        let gone = env.add_model("gone", b"gone");
        env.index(std::slice::from_ref(&gone));
        let hash_gone = env.hash(&gone);
        env.runtime
            .set_model_alias(&hash_gone, "gone")
            .expect("alias gone");
        env.runtime
            .set_auto_default("gone", Some(&hash_gone))
            .expect("default gone");
        std::fs::remove_file(&gone).expect("delete model file");
        env.engine.set_auto_ready(Some(19_004));
        env.engine.set_status(EngineStatus::Idle);
        env.runtime.note_stopped();
        let starts_before = env.engine.start_calls().len();
        let error = env
            .runtime
            .ensure_chat_ready("gone")
            .expect_err("missing file");
        assert!(matches!(error, AutoLoadError::LaunchFailed { .. }));
        assert!(error.message().contains("model file not found"));
        assert_eq!(env.engine.start_calls().len(), starts_before);
        {
            let mut store = env.runtime.inner.store.lock();
            store.ensure_entry("deadbeef", Some("ghost"), "ghost");
            store.set_default("ghost", Some("deadbeef"));
            store
                .save_to_path(&env.profile_dir.join("api_models.json"))
                .expect("save store");
        }
        let error = env
            .runtime
            .ensure_chat_ready("ghost")
            .expect_err("missing index");
        assert!(matches!(error, AutoLoadError::LaunchFailed { .. }));
        assert!(error.message().contains("not indexed"));
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "covers validation, state views, and conflict semantics"
    )]
    fn alias_validation_errors_ready_conflict_and_state_views() {
        let env = TestEnv::immediate(18_010);
        let model_a = env.add_model("model-a", b"a");
        let model_b = env.add_model("model-b", b"b");
        let model_c = env.add_model("model-c", b"c");
        env.index(&[model_a.clone(), model_b.clone(), model_c.clone()]);
        let hash_a = env.hash(&model_a);
        let hash_b = env.hash(&model_b);
        let hash_c = env.hash(&model_c);
        env.runtime
            .set_model_alias(&hash_a, "qwen4-35b")
            .expect("alias a");
        env.runtime
            .set_model_alias(&hash_b, "llama3")
            .expect("alias b");
        env.runtime
            .set_model_alias(&hash_c, "mistral")
            .expect("alias c");
        env.runtime
            .set_auto_default("llama3", Some(&hash_b))
            .expect("default b");

        assert_eq!(
            env.runtime.models_view_for_gateway(),
            ModelsView::Static {
                aliases: vec!["llama3".to_owned()]
            }
        );
        assert_eq!(env.runtime.available_aliases(), vec!["llama3".to_owned()]);

        let missing = env
            .runtime
            .ensure_chat_ready("")
            .expect_err("missing model");
        assert!(matches!(missing, AutoLoadError::ModelRequired { .. }));
        assert_eq!(missing.status().as_u16(), 400);
        assert_eq!(missing.kind(), "invalid_request");
        assert!(missing.message().contains("available aliases: llama3"));
        let blank = env
            .runtime
            .ensure_chat_ready("   ")
            .expect_err("blank model");
        assert!(matches!(blank, AutoLoadError::ModelRequired { .. }));

        for requested in ["qwen4", "llama", "LLAMA3 ", "gpt-4o"] {
            let error = env
                .runtime
                .ensure_chat_ready(requested)
                .expect_err("alias must match exactly, ignoring case only");
            match &error {
                AutoLoadError::UnknownModel {
                    requested: inner,
                    available,
                } => {
                    assert_eq!(inner, requested);
                    assert_eq!(available, &vec!["llama3".to_owned()]);
                }
                other => panic!("expected unknown model for {requested:?}, got {other:?}"),
            }
            assert_eq!(error.status().as_u16(), 400);
            assert_eq!(error.kind(), "model_not_found");
            assert!(error.message().contains("available aliases: llama3"));
        }

        // Failed state still permits auto-loading an enabled alias.
        env.engine.set_status(EngineStatus::Failed {
            message: "previous crash".to_owned(),
            exit_code: Some(78),
        });
        let ready = env
            .runtime
            .ensure_chat_ready("LLAMA3")
            .expect("failed state auto-loads");
        assert_eq!(ready.model_name, "llama3");
        assert_eq!(ready.port, 18_010);
        assert_eq!(env.engine.start_calls().len(), 1);

        // Ready with a mismatching but known alias conflicts without hot-switching.
        env.engine.set_status(EngineStatus::Idle);
        env.runtime.note_stopped();
        env.engine.set_status(EngineStatus::Ready {
            port: 18_011,
            model_name: "qwen4-35b".to_owned(),
        });
        env.runtime
            .note_manual_start("qwen4-35b", Some(&model_a), Some(hash_a));
        env.runtime.tick();
        assert_eq!(
            env.runtime.models_view_for_gateway(),
            ModelsView::PassThrough { port: 18_011 }
        );
        assert_eq!(
            env.runtime.available_aliases(),
            vec!["qwen4-35b".to_owned()]
        );
        for known in ["llama3", "mistral"] {
            let conflict = env
                .runtime
                .ensure_chat_ready(known)
                .expect_err("ready conflict");
            assert!(matches!(conflict, AutoLoadError::Conflict { .. }));
            assert_eq!(conflict.status().as_u16(), 409);
            assert_eq!(conflict.kind(), "model_conflict");
            assert!(conflict.message().contains("running model is 'qwen4-35b'"));
            assert!(
                conflict
                    .message()
                    .contains("hot-switching is not supported")
            );
        }
        assert_eq!(env.engine.start_calls().len(), 1);
        assert_eq!(env.engine.stop_calls(), 0);
        // Unknown aliases, including a prefix of the running alias, are a 400
        // listing the available aliases and start no engine.
        for unknown in ["gpt-4o", "qwen4"] {
            let error = env
                .runtime
                .ensure_chat_ready(unknown)
                .expect_err("unknown alias while ready");
            match &error {
                AutoLoadError::UnknownModel {
                    requested: inner,
                    available,
                } => {
                    assert_eq!(inner, unknown);
                    assert_eq!(available, &vec!["qwen4-35b".to_owned()]);
                }
                other => panic!("expected unknown model for {unknown:?}, got {other:?}"),
            }
            assert_eq!(error.status().as_u16(), 400);
            assert_eq!(error.kind(), "model_not_found");
            assert!(error.message().contains("available aliases: qwen4-35b"));
        }
        assert_eq!(env.engine.start_calls().len(), 1);
        let ready = env
            .runtime
            .ensure_chat_ready("QWEN4-35B")
            .expect("running alias matches");
        assert_eq!(ready.port, 18_011);
        assert_eq!(ready.model_name, "qwen4-35b");
        assert_eq!(env.engine.start_calls().len(), 1);

        // Starting another alias exposes only the loading alias; unknown names
        // get a 400 listing it while known names stay a 409 conflict.
        env.runtime.note_stopped();
        env.engine.set_status(EngineStatus::Starting {
            model_name: "llama3".to_owned(),
            port: 18_012,
            detail: "loading".to_owned(),
        });
        env.runtime
            .note_manual_start("llama3", Some(&model_b), Some(hash_b));
        assert_eq!(
            env.runtime.models_view_for_gateway(),
            ModelsView::Static {
                aliases: vec!["llama3".to_owned()]
            }
        );
        assert_eq!(env.runtime.available_aliases(), vec!["llama3".to_owned()]);
        let unknown = env
            .runtime
            .ensure_chat_ready("gpt-4o")
            .expect_err("unknown alias while starting");
        match &unknown {
            AutoLoadError::UnknownModel {
                requested: inner,
                available,
            } => {
                assert_eq!(inner, "gpt-4o");
                assert_eq!(available, &vec!["llama3".to_owned()]);
            }
            other => panic!("expected unknown model while starting, got {other:?}"),
        }
        assert_eq!(unknown.status().as_u16(), 400);
        assert_eq!(unknown.kind(), "model_not_found");
        assert!(unknown.message().contains("available aliases: llama3"));
        for known in ["qwen4-35b", "mistral"] {
            let conflict = env
                .runtime
                .ensure_chat_ready(known)
                .expect_err("starting conflict");
            assert!(matches!(conflict, AutoLoadError::Conflict { .. }));
            assert_eq!(conflict.status().as_u16(), 409);
            assert!(conflict.message().contains("llama3"));
            assert!(conflict.message().contains("currently loading"));
        }
    }

    #[test]
    fn idle_unload_tracks_only_chat_completion_activity_in_flight_and_success() {
        let env = TestEnv::immediate(18_100);
        let model = env.add_model("idle-model", b"idle");
        env.index(std::slice::from_ref(&model));
        let hash = env.hash(&model);
        env.runtime.set_model_alias(&hash, "qwen4").expect("alias");
        env.runtime
            .set_auto_default("qwen4", Some(&hash))
            .expect("default");
        assert_eq!(env.runtime.idle_unload_minutes(), 30);
        assert!(env.runtime.set_idle_unload_minutes(7).is_err());

        let ready = env.runtime.ensure_chat_ready("qwen4").expect("load");
        assert_eq!(ready.port, 18_100);
        assert_eq!(env.engine.start_calls().len(), 1);
        env.runtime.tick();

        // Default 30 minutes: 29m59.999s keeps the engine; probes do not reset activity.
        env.clock.advance(30 * 60_000 - 1);
        env.runtime.tick();
        assert_eq!(env.engine.stop_calls(), 0);
        let _ = env.runtime.models_view_for_gateway();
        let _ = env.runtime.available_aliases();
        env.runtime.tick();
        assert_eq!(env.engine.stop_calls(), 0);
        env.clock.advance(1);
        env.runtime.tick();
        assert_eq!(env.engine.stop_calls(), 1);
        assert!(matches!(env.engine.status(), EngineStatus::Idle));
        assert_eq!(
            env.runtime.models_view_for_gateway(),
            ModelsView::Static {
                aliases: vec!["qwen4".to_owned()]
            }
        );

        // After unload the next request auto-loads again.
        env.engine.set_auto_ready(Some(18_101));
        let ready = env.runtime.ensure_chat_ready("qwen4").expect("reload");
        assert_eq!(ready.port, 18_101);
        assert_eq!(env.engine.start_calls().len(), 2);

        // 5-minute option: in-flight requests protect the engine.
        env.runtime.set_idle_unload_minutes(5).expect("5 min");
        env.runtime.note_chat_started();
        env.clock.advance(10 * 60_000);
        env.runtime.tick();
        assert_eq!(env.engine.stop_calls(), 1, "in-flight must block unload");

        // A completed chat request (even unsuccessful) resets activity.
        env.runtime
            .note_chat_completed(Some("qwen4"), false, env.clock.now_ms());
        env.runtime.tick();
        assert_eq!(env.engine.stop_calls(), 1);
        env.clock.advance(5 * 60_000 - 1);
        env.runtime.tick();
        assert_eq!(env.engine.stop_calls(), 1);
        env.clock.advance(1);
        env.runtime.tick();
        assert_eq!(env.engine.stop_calls(), 2);
        assert!(matches!(env.engine.status(), EngineStatus::Idle));

        // Success timestamps update only for successful callbacks, never mappings/defaults.
        env.engine.set_auto_ready(Some(18_102));
        let ready = env
            .runtime
            .ensure_chat_ready("qwen4")
            .expect("reload for success");
        assert_eq!(ready.port, 18_102);
        env.runtime
            .set_idle_unload_minutes(0)
            .expect("disable unload");
        env.runtime.note_chat_started();
        env.runtime
            .note_chat_completed(Some("QWEN4"), false, env.clock.now_ms());
        assert_eq!(env.row(&hash).last_success_unix_ms, 0);

        env.clock.advance(1_234);
        env.runtime.note_chat_started();
        let first_success = env.clock.now_ms();
        env.runtime
            .note_chat_completed(Some("qwen4"), true, first_success);
        assert_eq!(env.row(&hash).last_success_unix_ms, first_success);

        env.clock.advance(500);
        env.runtime.note_chat_started();
        env.runtime
            .note_chat_completed(Some("qwen4"), false, env.clock.now_ms());
        assert_eq!(env.row(&hash).last_success_unix_ms, first_success);

        env.clock.advance(500);
        env.runtime.note_chat_started();
        let second_success = env.clock.now_ms();
        env.runtime
            .note_chat_completed(Some("qwen4"), true, second_success);
        assert_eq!(env.row(&hash).last_success_unix_ms, second_success);

        let persisted = ApiModelsStore::load_from_path(&env.profile_dir.join("api_models.json"));
        assert_eq!(persisted.models[&hash].last_success_unix_ms, second_success);
        assert_eq!(persisted.models[&hash].alias, "qwen4");
        assert_eq!(
            persisted
                .auto_load_defaults
                .get("qwen4")
                .map(String::as_str),
            Some(hash.as_str())
        );

        // Off (0) never unloads, even after a day.
        let stops_before = env.engine.stop_calls();
        env.clock.advance(24 * 60 * 60_000);
        env.runtime.tick();
        assert_eq!(env.engine.stop_calls(), stops_before);
        assert!(matches!(env.engine.status(), EngineStatus::Ready { .. }));
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "verifies all help snapshot states and default versus actual models"
    )]
    fn help_snapshot_reports_idle_starting_ready_default_and_actual_models() {
        let env = TestEnv::new();
        let model_a = env.add_model("model-a", b"a");
        let model_b = env.add_model("model-b", b"b");
        let model_c = env.add_model("model-c", b"c");
        let mut launch = LaunchProfile::new_for_model("model-a");
        launch.alias = Some("qwen4".to_owned());
        launch
            .save_to_path(&env.params_dir.join("model-a.launch.json"))
            .expect("launch profile");
        env.index(&[model_a.clone(), model_b.clone(), model_c.clone()]);
        let hash_a = env.hash(&model_a);
        let hash_b = env.hash(&model_b);
        let hash_c = env.hash(&model_c);
        env.runtime
            .set_model_alias(&hash_b, "qwen4")
            .expect("b shared alias");
        env.runtime
            .set_model_alias(&hash_c, "llama3")
            .expect("c alias");
        env.runtime
            .set_auto_default("qwen4", Some(&hash_a))
            .expect("default a");

        // Idle snapshot: minimal static JSON, only enabled default alias listed.
        let snapshot = env.runtime.help_snapshot();
        assert_eq!(snapshot.state_label, "Idle");
        let json: serde_json::Value =
            serde_json::from_str(snapshot.models_json.as_deref().expect("idle models json"))
                .expect("parse models json");
        assert_eq!(json["object"], "list");
        let data = json["data"].as_array().expect("model data");
        assert_eq!(data.len(), 1);
        assert_eq!(data[0]["id"], "qwen4");
        assert_eq!(data[0]["object"], "model");
        assert_eq!(data[0]["owned_by"], "basalt-ui");
        assert!(data[0].get("x_basalt").is_none());
        assert!(data[0].get("context_length").is_none());
        let row = snapshot
            .aliases
            .iter()
            .find(|row| row.alias == "qwen4")
            .expect("qwen4 row");
        let default_model = row.default_model.as_ref().expect("default model");
        assert_eq!(default_model.name, "model-a");
        assert_eq!(default_model.hash_short, short_hash(&hash_a));
        assert!(row.default_config.contains(".launch.json:"));
        assert_eq!(row.actual_state, "Idle");
        assert!(row.actual_model.is_none());
        assert!(row.actual_config.is_empty());
        let llama = snapshot
            .aliases
            .iter()
            .find(|row| row.alias == "llama3")
            .expect("llama3 row");
        assert!(llama.default_model.is_none());
        assert_eq!(llama.actual_state, "Idle");

        // Starting snapshot: only the loading alias and its actual model.
        env.engine.set_status(EngineStatus::Starting {
            model_name: "qwen4".to_owned(),
            port: 18_200,
            detail: "loading".to_owned(),
        });
        env.runtime
            .note_manual_start("qwen4", Some(&model_a), Some(hash_a.clone()));
        let snapshot = env.runtime.help_snapshot();
        assert_eq!(snapshot.state_label, "Starting");
        let json: serde_json::Value = serde_json::from_str(
            snapshot
                .models_json
                .as_deref()
                .expect("starting models json"),
        )
        .expect("parse starting json");
        let data = json["data"].as_array().expect("starting data");
        assert_eq!(data.len(), 1);
        assert_eq!(data[0]["id"], "qwen4");
        let row = snapshot
            .aliases
            .iter()
            .find(|row| row.alias == "qwen4")
            .expect("qwen4 row");
        assert_eq!(row.actual_state, "Starting");
        assert_eq!(row.actual_model.as_ref().expect("actual").name, "model-a");
        assert_eq!(
            row.actual_model.as_ref().expect("actual").hash_short,
            short_hash(&hash_a)
        );
        assert!(row.actual_config.contains(".launch.json:"));
        assert_eq!(
            env.runtime.models_view_for_gateway(),
            ModelsView::Static {
                aliases: vec!["qwen4".to_owned()]
            }
        );
        assert_eq!(env.runtime.available_aliases(), vec!["qwen4".to_owned()]);

        // Ready snapshot: raw upstream body is shown as cached; running model is A.
        env.engine.set_status(EngineStatus::Ready {
            port: 18_200,
            model_name: "qwen4".to_owned(),
        });
        *env.runtime.inner.help_models_json.lock() = Some((
            18_200,
            "{\"object\":\"list\",\"data\":[{\"id\":\"qwen4\",\"x_custom\":\"kept\"}]}".to_owned(),
        ));
        env.runtime.tick();
        assert!(env.row(&hash_a).is_running);
        assert!(!env.row(&hash_b).is_running);
        let snapshot = env.runtime.help_snapshot();
        assert_eq!(snapshot.state_label, "Ready");
        assert!(
            snapshot
                .models_json
                .as_deref()
                .expect("cached models body")
                .contains("x_custom")
        );
        let row = snapshot
            .aliases
            .iter()
            .find(|row| row.alias == "qwen4")
            .expect("qwen4 row");
        assert_eq!(row.actual_state, "Ready");
        assert_eq!(row.actual_model.as_ref().expect("actual").name, "model-a");
        assert_eq!(
            env.runtime.models_view_for_gateway(),
            ModelsView::PassThrough { port: 18_200 }
        );
        assert_eq!(env.runtime.available_aliases(), vec!["qwen4".to_owned()]);

        // Switching the default to B while A is still running is display-only and flagged.
        env.runtime
            .set_auto_default("qwen4", Some(&hash_b))
            .expect("default b");
        assert_eq!(env.engine.stop_calls(), 0);
        assert!(matches!(env.engine.status(), EngineStatus::Ready { .. }));
        assert!(env.row(&hash_b).is_auto_default);
        assert!(!env.row(&hash_a).is_auto_default);
        let snapshot = env.runtime.help_snapshot();
        let row = snapshot
            .aliases
            .iter()
            .find(|row| row.alias == "qwen4")
            .expect("qwen4 row");
        assert_eq!(row.default_model.as_ref().expect("default").name, "model-b");
        assert_eq!(row.actual_model.as_ref().expect("actual").name, "model-a");
        assert!(row.actual_config.contains("differs from default model"));
    }

    #[test]
    fn startup_sync_prunes_index_and_store_to_library() {
        let env = TestEnv::new();
        let model_lib = env.add_model("m-lib", b"lib-bytes");
        let model_legacy = env.add_model("m-legacy", b"legacy-bytes");

        let mut index = ModelIndex::default();
        let mut store = ApiModelsStore::default();
        let mut hashes: BTreeMap<&str, String> = BTreeMap::new();
        for (path, stem, alias) in [
            (&model_lib, "m-lib", "lib-alias"),
            (&model_legacy, "m-legacy", "legacy-alias"),
        ] {
            let entry = build_index_entry(path).expect("index entry");
            let hash = entry.sha256.to_ascii_lowercase();
            index.upsert(entry);
            store.ensure_entry(&hash, Some(alias), stem);
            store.set_default(alias, Some(&hash));
            hashes.insert(stem, hash);
        }
        let lib_hash = hashes["m-lib"].clone();
        let legacy_hash = hashes["m-legacy"].clone();
        env.runtime.inner.index.lock().clone_from(&index);
        env.runtime.inner.store.lock().clone_from(&store);
        index
            .save_to_path(&env.profile_dir.join("models.json"))
            .expect("save index");
        store
            .save_to_path(&env.profile_dir.join("api_models.json"))
            .expect("save store");

        let gen_before = env.runtime.generation();
        env.runtime.enqueue_startup_sync(vec![model_lib.clone()]);
        assert!(
            env.runtime.generation() > gen_before,
            "pruning must bump the generation"
        );

        // Only the library model survives in the index; the legacy hash loses its
        // store entry and auto-load default.
        assert!(env.runtime.hash_for_model_path(&model_lib).is_some());
        assert!(env.runtime.hash_for_model_path(&model_legacy).is_none());
        {
            let store = env.runtime.inner.store.lock();
            assert!(store.models.contains_key(&lib_hash));
            assert!(!store.models.contains_key(&legacy_hash));
            assert!(store.is_default_for("lib-alias", &lib_hash));
            assert!(!store.is_default_for("legacy-alias", &legacy_hash));
            drop(store);
        }

        // The persisted files match the pruned state.
        let persisted_index = ModelIndex::load_from_path(&env.profile_dir.join("models.json"));
        assert_eq!(persisted_index.models.len(), 1);
        assert!(persisted_index.entry_by_path(&model_lib).is_some());
        let persisted_store =
            ApiModelsStore::load_from_path(&env.profile_dir.join("api_models.json"));
        assert!(persisted_store.models.contains_key(&lib_hash));
        assert!(!persisted_store.models.contains_key(&legacy_hash));
        assert!(persisted_store.is_default_for("lib-alias", &lib_hash));
        assert!(!persisted_store.is_default_for("legacy-alias", &legacy_hash));
    }

    #[test]
    fn shared_content_hash_keeps_store_state_until_last_path_removed() {
        let env = TestEnv::new();
        let model_a = env.add_model("shared-a", b"same-bytes");
        let model_b = env.add_model("shared-b", b"same-bytes");
        env.index(&[model_a.clone(), model_b.clone()]);
        let hash = env.hash(&model_a);
        assert_eq!(hash, env.hash(&model_b));
        env.runtime
            .set_model_alias(&hash, "shared-alias")
            .expect("shared alias");
        env.runtime
            .set_auto_default("shared-alias", Some(&hash))
            .expect("default");

        // Removing the first path drops its index entry but keeps the shared hash's
        // alias and auto-load default.
        env.runtime.remove_library_model(&model_a);
        assert!(env.runtime.hash_for_model_path(&model_a).is_none());
        assert!(env.runtime.hash_for_model_path(&model_b).is_some());
        assert_eq!(env.alias(&model_b), "shared-alias");
        assert!(env.row(&hash).is_auto_default);
        {
            let persisted_index = ModelIndex::load_from_path(&env.profile_dir.join("models.json"));
            assert_eq!(persisted_index.models.len(), 1);
            assert!(persisted_index.entry_by_path(&model_b).is_some());
            let persisted_store =
                ApiModelsStore::load_from_path(&env.profile_dir.join("api_models.json"));
            assert!(persisted_store.models.contains_key(&hash));
            assert!(persisted_store.is_default_for("shared-alias", &hash));
        }

        // Removing the last path drops the index entry and the store hash/default.
        env.runtime.remove_library_model(&model_b);
        assert!(env.runtime.ui_rows().is_empty());
        let persisted_index = ModelIndex::load_from_path(&env.profile_dir.join("models.json"));
        assert!(persisted_index.models.is_empty());
        let persisted_store =
            ApiModelsStore::load_from_path(&env.profile_dir.join("api_models.json"));
        assert!(!persisted_store.models.contains_key(&hash));
        assert!(!persisted_store.is_default_for("shared-alias", &hash));
    }

    #[test]
    fn resync_all_configs_skips_config_models_outside_the_index() {
        let env = TestEnv::new();
        let model_lib = env.add_model("m-lib", b"lib");
        let model_stray = env.add_model("m-stray", b"stray");
        env.index(std::slice::from_ref(&model_lib));
        let lib_hash = env.hash(&model_lib);
        env.runtime
            .set_model_alias(&lib_hash, "lib-alias")
            .expect("alias");

        let cfg_lib = env.write_config("lib.config.json", &model_lib, "stale-lib");
        let cfg_stray = env.write_config("stray.config.json", &model_stray, "stray-alias");
        let stray_before = std::fs::read_to_string(&cfg_stray).expect("read stray config");

        env.runtime.resync_all_configs();

        // The stray model is neither indexed nor stored, and its config stays untouched.
        assert!(env.runtime.hash_for_model_path(&model_stray).is_none());
        {
            let index = env.runtime.inner.index.lock();
            assert_eq!(index.models.len(), 1);
        }
        {
            let store = env.runtime.inner.store.lock();
            assert_eq!(store.models.len(), 1);
            assert!(store.models.contains_key(&lib_hash));
            drop(store);
        }
        assert_eq!(
            std::fs::read_to_string(&cfg_stray).expect("read stray config"),
            stray_before
        );

        // The indexed model still syncs: its stale config alias is rewritten.
        assert_eq!(env.alias(&model_lib), "lib-alias");
        assert_eq!(read_config_alias(&cfg_lib).as_deref(), Some("lib-alias"));
    }

    #[test]
    fn config_alias_event_ignores_models_outside_the_index() {
        let env = TestEnv::new();
        let model_lib = env.add_model("m-lib", b"lib");
        let model_stray = env.add_model("m-stray", b"stray");
        env.index(std::slice::from_ref(&model_lib));
        let lib_hash = env.hash(&model_lib);

        let cfg_stray = env.write_config("stray.config.json", &model_stray, "stray-alias");
        env.runtime
            .apply_config_alias_event(&cfg_stray, "external-stray", None);

        assert!(env.runtime.hash_for_model_path(&model_stray).is_none());
        {
            let index = env.runtime.inner.index.lock();
            assert_eq!(index.models.len(), 1);
        }
        {
            let store = env.runtime.inner.store.lock();
            assert_eq!(store.models.len(), 1);
            assert!(store.models.contains_key(&lib_hash));
            drop(store);
        }
        assert_eq!(
            read_config_alias(&cfg_stray).as_deref(),
            Some("stray-alias")
        );
    }

    #[test]
    fn remove_library_model_prunes_index_store_and_persistence() {
        let env = TestEnv::new();
        let model_a = env.add_model("rm-a", b"aaa");
        let model_b = env.add_model("rm-b", b"bbb");
        env.index(&[model_a.clone(), model_b.clone()]);
        let hash_a = env.hash(&model_a);
        let hash_b = env.hash(&model_b);
        env.runtime
            .set_model_alias(&hash_a, "alias-a")
            .expect("alias a");
        env.runtime
            .set_auto_default("alias-a", Some(&hash_a))
            .expect("default a");
        env.runtime
            .set_model_alias(&hash_b, "alias-b")
            .expect("alias b");

        env.runtime.remove_library_model(&model_a);

        // The removed model disappears from the panel rows; the other model is intact.
        let rows = env.runtime.ui_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].hash, hash_b);
        assert!(env.runtime.hash_for_model_path(&model_a).is_none());
        assert!(env.runtime.hash_for_model_path(&model_b).is_some());

        // Both profile files reflect the removal.
        let persisted_index = ModelIndex::load_from_path(&env.profile_dir.join("models.json"));
        assert_eq!(persisted_index.models.len(), 1);
        assert!(persisted_index.entry_by_path(&model_b).is_some());
        let persisted_store =
            ApiModelsStore::load_from_path(&env.profile_dir.join("api_models.json"));
        assert!(!persisted_store.models.contains_key(&hash_a));
        assert!(!persisted_store.is_default_for("alias-a", &hash_a));
        assert!(persisted_store.models.contains_key(&hash_b));
        assert_eq!(persisted_store.models[&hash_b].alias, "alias-b");

        // A second removal of the same path is a harmless no-op.
        env.runtime.remove_library_model(&model_a);
        let persisted_index = ModelIndex::load_from_path(&env.profile_dir.join("models.json"));
        assert_eq!(persisted_index.models.len(), 1);
    }
}
