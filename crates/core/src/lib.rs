//! Basalt UI core domain types: settings, theme, language, and gateway constants.
//!
//! This crate stays UI-free so it can be shared across the desktop shell, platform helpers,
//! engine supervisors, and tests.

use std::path::Path;

pub mod launch;
pub mod presets;

/// Default bind host used by the local OpenAI Chat compatible gateway.
pub const DEFAULT_GATEWAY_HOST: &str = "127.0.0.1";

/// Default TCP port used by the local OpenAI Chat compatible gateway.
pub const DEFAULT_GATEWAY_PORT: u16 = 15554;

/// Smallest UI scale percentage accepted by [`Settings`].
pub const MIN_SCALE_PCT: u32 = 80;

/// Largest UI scale percentage accepted by [`Settings`].
pub const MAX_SCALE_PCT: u32 = 150;

/// Default UI scale percentage (`100` = 1.0x).
pub const DEFAULT_SCALE_PCT: u32 = 100;

/// Errors produced by `basalt-core`.
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    /// Underlying filesystem failure.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization or deserialization failure.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    /// A TCP port value that cannot be bound by the gateway.
    #[error("invalid gateway port: {0}")]
    InvalidPort(u16),

    /// A bind host string that cannot be parsed as a valid IP address or `localhost`.
    #[error("invalid gateway host: {0}")]
    InvalidHost(String),

    /// A launch profile failed schema or range validation.
    #[error("invalid launch profile: {0}")]
    InvalidProfile(String),
}

/// Visual theme selected by the user.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    /// Light palette.
    #[default]
    Light,
    /// Dark palette.
    Dark,
    /// Deep-grey charcoal palette.
    Charcoal,
}

/// PyPI mirror selected for installing Basalt's Python dependencies.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PypiMirror {
    /// Tsinghua TUNA PyPI mirror (default for mainland China).
    #[default]
    Tsinghua,
    /// USTC PyPI mirror.
    Ustc,
    /// Official PyPI index.
    Official,
}

impl PypiMirror {
    /// Returns the simple index URL passed to `uv pip install --index-url` or `pip install -i`.
    #[must_use]
    pub const fn index_url(self) -> &'static str {
        match self {
            Self::Tsinghua => "https://pypi.tuna.tsinghua.edu.cn/simple",
            Self::Ustc => "https://mirrors.ustc.edu.cn/pypi/simple",
            Self::Official => "https://pypi.org/simple",
        }
    }
}

/// GitHub mirror strategy used when downloading Basalt releases or `uv` binaries.
///
/// Mirrors act strictly as byte carriers (`<mirror>/<official_url>`); official SHA-256
/// verification is always enforced regardless of mirror selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GithubMirror {
    /// Direct connection to `github.com` / `api.github.com` without a proxy prefix.
    Direct,
    /// `https://gh-proxy.com` mirror prefix (default for mainland China networks; falls back to direct).
    #[default]
    GhProxy,
    /// User-supplied custom mirror prefix (`Settings::github_custom_mirror`).
    Custom,
}

impl GithubMirror {
    /// Returns the built-in mirror URL prefix, if any (`None` for [`Self::Direct`] or [`Self::Custom`]).
    #[must_use]
    pub const fn preset_prefix(self) -> Option<&'static str> {
        match self {
            Self::Direct | Self::Custom => None,
            Self::GhProxy => Some("https://gh-proxy.com"),
        }
    }
}

/// Model download source identifier used for priority ordering and mirror selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DownloadSourceKind {
    /// ModelScope (`https://modelscope.cn`) — partial catalog, full-speed domestic downloads.
    ModelScope,
    /// Hugging Face Mirror (`https://hf-mirror.com`) — full HF catalog via domestic mirror.
    HfMirror,
    /// Official Hugging Face (`https://huggingface.co`).
    HuggingFace,
}

impl DownloadSourceKind {
    /// Returns the default priority order (`ModelScope` -> `HfMirror` -> `HuggingFace`).
    #[must_use]
    pub const fn default_order() -> [Self; 3] {
        [Self::ModelScope, Self::HfMirror, Self::HuggingFace]
    }
}

/// Persisted priority entry for a model download source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DownloadSourcePref {
    /// Source identifier.
    pub source: DownloadSourceKind,
    /// Whether this source participates in automatic download priority fallback.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// Default model download source priority: ModelScope -> HF Mirror -> HuggingFace Official.
#[must_use]
pub fn default_download_sources() -> Vec<DownloadSourcePref> {
    DownloadSourceKind::default_order()
        .into_iter()
        .map(|source| DownloadSourcePref {
            source,
            enabled: true,
        })
        .collect()
}

/// Converts a repository ID (`owner/repo`) into the flat `--local-dir` folder name
/// (`owner-repo`), matching `D:\models\SC117-Qwen4-35B-A3B-abliterated-Basalt`.
#[must_use]
pub fn repo_local_dir_name(repo_id: &str) -> String {
    let trimmed = repo_id.trim().trim_matches('/');
    let replaced = trimmed.replace(['/', '\\'], "-");
    let cleaned: String = replaced
        .chars()
        .map(|c| {
            if matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    if cleaned.is_empty() {
        "model".to_owned()
    } else {
        cleaned
    }
}

/// Adaptively resolves the target local directory for `owner/repo` under `base_dir`,
/// supporting both `<dir>/<owner>/<repo>` and `<dir>/<owner>-<repo>` layouts:
/// 1. Reuses `<base_dir>/<owner>/<repo>` if it already exists.
/// 2. Reuses `<base_dir>/<owner>-<repo>` if it already exists.
/// 3. Uses `<base_dir>/<owner>/<repo>` if `<base_dir>/<owner>` already exists as a folder.
/// 4. Otherwise defaults to `<base_dir>/<owner>-<repo>`.
#[must_use]
pub fn resolve_repo_local_dir(base_dir: &Path, repo_id: &str) -> std::path::PathBuf {
    let flat = base_dir.join(repo_local_dir_name(repo_id));
    let trimmed = repo_id.trim().trim_matches('/');
    if let Some((owner_raw, repo_raw)) = trimmed.split_once('/') {
        let owner = repo_local_dir_name(owner_raw);
        let repo = repo_local_dir_name(repo_raw);
        let nested_owner = base_dir.join(&owner);
        let nested = nested_owner.join(&repo);
        if nested.is_dir() {
            return nested;
        }
        if flat.is_dir() {
            return flat;
        }
        if nested_owner.is_dir() {
            return nested;
        }
    }
    flat
}

/// UI language selected by the user.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Language {
    /// Simplified Chinese.
    #[serde(rename = "zh-CN")]
    #[default]
    ZhCn,
    /// English.
    #[serde(rename = "en")]
    En,
}

impl Language {
    /// Returns the BCP-47 locale tag used by the i18n runtime.
    pub const fn as_locale(self) -> &'static str {
        match self {
            Self::ZhCn => "zh-CN",
            Self::En => "en",
        }
    }
}

/// A named Bearer API key protecting the local OpenAI Chat gateway.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ApiKeyEntry {
    /// Stable unique identifier for UI actions.
    pub id: String,
    /// Human-readable label chosen by the user (e.g. `Cherry Studio`, `Cursor`).
    pub name: String,
    /// Secret Bearer token value (`sk-basalt-...`).
    pub key: String,
    /// Whether this key is currently active.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

const fn default_true() -> bool {
    true
}

impl ApiKeyEntry {
    /// Creates a newly generated enabled API key entry with the given label.
    pub fn generate(name: impl Into<String>) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let now_nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        // Mix wall-clock nanos, process id, and a monotonic counter via SplitMix64 for a
        // high-entropy local token without extra RNG crates.
        let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let pid = u64::from(std::process::id());
        let mut s1 =
            (now_nanos as u64) ^ pid.rotate_left(17) ^ seq.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut s2 = ((now_nanos >> 64) as u64) ^ s1.rotate_left(29) ^ 0xbf58_476d_1ce4_e5b9;
        let a = splitmix64(&mut s1);
        let b = splitmix64(&mut s2);
        let c = splitmix64(&mut s1);
        let id = format!("key-{a:016x}");
        let key = format!("sk-basalt-{b:016x}{c:016x}");
        let trimmed = name.into().trim().to_owned();
        let display_name = if trimmed.is_empty() {
            "Default Key".to_owned()
        } else {
            trimmed
        };
        Self {
            id,
            name: display_name,
            key,
            enabled: true,
        }
    }

    /// Returns a masked preview safe for on-screen display (`sk-basalt-xxxx...yyyy`).
    pub fn masked_key(&self) -> String {
        if self.key.len() <= 18 {
            return self.key.clone();
        }
        format!("{}...{}", &self.key[..14], &self.key[self.key.len() - 4..])
    }
}

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Persisted user preferences.
#[expect(
    clippy::struct_excessive_bools,
    reason = "persisted user settings hold independent boolean toggles (auth, startup, tray, gh CLI)"
)]
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Active visual theme.
    pub theme: ThemeMode,
    /// Active UI language.
    pub language: Language,
    /// Local OpenAI Chat gateway bind host (e.g. `127.0.0.1` or `0.0.0.0`).
    pub gateway_host: String,
    /// Local OpenAI Chat gateway TCP port.
    pub gateway_port: u16,
    /// When `false`, the gateway runs in passwordless local mode even if keys are saved.
    #[serde(default)]
    pub gateway_require_api_key: bool,
    /// Named Bearer API keys protecting `/v1/*` routes when `gateway_require_api_key` is enabled.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gateway_api_keys: Vec<ApiKeyEntry>,
    /// UI scale percentage, clamped to [`MIN_SCALE_PCT`]..=[`MAX_SCALE_PCT`].
    pub scale_pct: u32,
    /// Optional explicit path to `basalt.exe` overriding auto-discovery under `data/engines/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basalt_exe_path: Option<String>,
    /// Optional explicit path to `uv` / `uv.exe` (highest priority over PATH and `data/tools/`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uv_exe_path: Option<String>,
    /// PyPI mirror used when installing Basalt's Python requirements.
    #[serde(default)]
    pub pypi_mirror: PypiMirror,
    /// GitHub mirror strategy for Basalt engine updates and `uv` binary downloads.
    #[serde(default)]
    pub github_mirror: GithubMirror,
    /// Custom GitHub mirror prefix used when `github_mirror == GithubMirror::Custom`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub github_custom_mirror: String,
    /// Whether to prefer the local `gh` CLI for GitHub release checks and downloads when available.
    #[serde(default = "default_true")]
    pub github_prefer_gh_cli: bool,
    /// Whether Basalt UI registers itself to launch automatically at OS login.
    #[serde(default)]
    pub launch_at_startup: bool,
    /// Whether clicking the window close button hides Basalt UI into the system tray instead of exiting.
    #[serde(default)]
    pub minimize_to_tray_on_close: bool,
    /// Optional explicit directory scanned for local models instead of default `data/models/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models_dir: Option<String>,
    /// Optional explicit base directory where downloaded models are saved (`<dir>/<owner>-<repo>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models_download_dir: Option<String>,
    /// Ordered model download source priority list (each source can be toggled or reordered).
    #[serde(default = "default_download_sources")]
    pub download_sources: Vec<DownloadSourcePref>,
    /// Persistent user-curated library of model file paths added across one or more directories.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub library_models: Vec<String>,
    /// Model library paths the user pinned as favorites on the Models workspace.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned_models: Vec<String>,
    /// Custom raw CLI argument string passed directly to `basalt.exe`.
    #[serde(default)]
    pub custom_launch_args: String,
    /// Whether Basalt UI automatically checks GitHub Releases for self-updates (once per day).
    #[serde(default = "default_true")]
    pub app_auto_check_updates: bool,
    /// Whether Basalt UI automatically downloads and installs a detected self-update.
    #[serde(default = "default_true")]
    pub app_auto_update: bool,
    /// Unix epoch milliseconds of the last self-update check attempt (manual or automatic).
    #[serde(default)]
    pub app_update_last_check_unix_ms: u64,
    /// Visible request-table columns in the Monitor page (10 flags, default all visible).
    #[serde(default = "default_monitor_visible_columns")]
    pub monitor_visible_columns: Vec<bool>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: ThemeMode::default(),
            language: Language::default(),
            gateway_host: DEFAULT_GATEWAY_HOST.to_owned(),
            gateway_port: DEFAULT_GATEWAY_PORT,
            gateway_require_api_key: false,
            gateway_api_keys: Vec::new(),
            scale_pct: DEFAULT_SCALE_PCT,
            basalt_exe_path: None,
            uv_exe_path: None,
            pypi_mirror: PypiMirror::default(),
            github_mirror: GithubMirror::default(),
            github_custom_mirror: String::new(),
            github_prefer_gh_cli: true,
            launch_at_startup: false,
            minimize_to_tray_on_close: false,
            models_dir: None,
            models_download_dir: None,
            download_sources: default_download_sources(),
            library_models: Vec::new(),
            pinned_models: Vec::new(),
            custom_launch_args: String::new(),
            app_auto_check_updates: true,
            app_auto_update: true,
            app_update_last_check_unix_ms: 0,
            monitor_visible_columns: default_monitor_visible_columns(),
        }
    }
}

fn default_monitor_visible_columns() -> Vec<bool> {
    vec![true; 10]
}

fn normalize_monitor_visible_columns(mut columns: Vec<bool>) -> Vec<bool> {
    columns.resize(10, true);
    columns.truncate(10);
    if !columns.iter().any(|visible| *visible) {
        return default_monitor_visible_columns();
    }
    columns
}

impl Settings {
    /// Validates that the configuration is internally consistent.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.gateway_port == 0 {
            return Err(CoreError::InvalidPort(self.gateway_port));
        }
        let host = self.gateway_host.trim();
        let valid_host =
            host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok();
        if !valid_host {
            return Err(CoreError::InvalidHost(self.gateway_host.clone()));
        }
        Ok(())
    }

    /// Returns the `<host>:<port>` bind address string for the gateway listener.
    pub fn gateway_bind_addr(&self) -> String {
        let host = self.gateway_host.trim();
        if host.is_empty() {
            format!("{DEFAULT_GATEWAY_HOST}:{}", self.gateway_port)
        } else {
            format!("{host}:{}", self.gateway_port)
        }
    }

    /// Returns the active GitHub mirror prefix (`https://...`), or `None` for direct access.
    #[must_use]
    pub fn github_mirror_prefix(&self) -> Option<String> {
        match self.github_mirror {
            GithubMirror::Direct => None,
            GithubMirror::GhProxy => Some("https://gh-proxy.com".to_owned()),
            GithubMirror::Custom => {
                let trimmed = self.github_custom_mirror.trim().trim_end_matches('/');
                if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
                    Some(trimmed.to_owned())
                } else {
                    None
                }
            }
        }
    }

    /// Returns all 3 download sources in the user's configured priority order, filling in any
    /// missing entries with `enabled = true` so upgrades stay backwards-compatible.
    #[must_use]
    pub fn normalized_download_sources(&self) -> Vec<DownloadSourcePref> {
        let mut out = Vec::with_capacity(3);
        for item in &self.download_sources {
            if !out
                .iter()
                .any(|existing: &DownloadSourcePref| existing.source == item.source)
            {
                out.push(*item);
            }
        }
        for src in DownloadSourceKind::default_order() {
            if !out.iter().any(|existing| existing.source == src) {
                out.push(DownloadSourcePref {
                    source: src,
                    enabled: true,
                });
            }
        }
        out
    }

    /// Returns the HTTP base URL of the local OpenAI Chat gateway for client connections.
    pub fn gateway_endpoint(&self) -> String {
        let host = self.gateway_host.trim();
        let client_host = if host.is_empty() || host == "0.0.0.0" || host == "::" {
            DEFAULT_GATEWAY_HOST
        } else {
            host
        };
        format!("http://{client_host}:{}/v1", self.gateway_port)
    }

    /// Returns all currently active API key strings when authentication is enabled.
    pub fn enabled_api_keys(&self) -> Vec<String> {
        if !self.gateway_require_api_key {
            return Vec::new();
        }
        self.gateway_api_keys
            .iter()
            .filter(|entry| entry.enabled && !entry.key.is_empty())
            .map(|entry| entry.key.clone())
            .collect()
    }

    /// Loads settings from `path`.
    ///
    /// A missing file yields [`Settings::default`]; an out-of-range `scale_pct` is clamped.
    pub fn load_from_path(path: &Path) -> Result<Self, CoreError> {
        let raw = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(CoreError::Io(err)),
        };
        let mut settings: Self = serde_json::from_str(&raw)?;
        settings.scale_pct = settings.scale_pct.clamp(MIN_SCALE_PCT, MAX_SCALE_PCT);
        settings.monitor_visible_columns =
            normalize_monitor_visible_columns(settings.monitor_visible_columns);
        settings.validate()?;
        Ok(settings)
    }

    /// Writes settings to `path` as pretty-printed JSON, creating parent directories if needed.
    pub fn save_to_path(&self, path: &Path) -> Result<(), CoreError> {
        self.validate()?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(self)?;
        std::fs::write(path, text)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn settings_path(dir: &TempDir) -> std::path::PathBuf {
        dir.path().join("nested").join("settings.json")
    }

    #[test]
    fn defaults_are_documented_values() {
        let settings = Settings::default();
        assert_eq!(settings.theme, ThemeMode::Light);
        assert_eq!(settings.language, Language::ZhCn);
        assert_eq!(settings.gateway_port, DEFAULT_GATEWAY_PORT);
        assert_eq!(settings.scale_pct, DEFAULT_SCALE_PCT);
        assert!(settings.validate().is_ok());
    }

    #[test]
    fn locale_tags_and_serialization_are_stable() {
        assert_eq!(Language::ZhCn.as_locale(), "zh-CN");
        assert_eq!(Language::En.as_locale(), "en");
        assert_eq!(
            serde_json::to_string(&Language::ZhCn).expect("serialize language"),
            "\"zh-CN\""
        );
        assert_eq!(
            serde_json::to_string(&ThemeMode::Charcoal).expect("serialize theme"),
            "\"charcoal\""
        );
    }

    #[test]
    fn gateway_endpoint_uses_configured_port() {
        let settings = Settings {
            gateway_port: 9000,
            ..Settings::default()
        };
        assert_eq!(settings.gateway_endpoint(), "http://127.0.0.1:9000/v1");
    }

    #[test]
    fn save_then_load_roundtrips() {
        let dir = TempDir::new().expect("tempdir");
        let path = settings_path(&dir);
        let settings = Settings {
            theme: ThemeMode::Dark,
            language: Language::En,
            gateway_host: "0.0.0.0".to_owned(),
            gateway_port: 16000,
            gateway_require_api_key: true,
            gateway_api_keys: vec![ApiKeyEntry {
                id: "key-1".to_owned(),
                name: "Cherry Studio".to_owned(),
                key: "sk-basalt-test-key".to_owned(),
                enabled: true,
            }],
            scale_pct: 125,
            basalt_exe_path: None,
            uv_exe_path: Some("D:\\tools\\uv\\uv.exe".to_owned()),
            pypi_mirror: PypiMirror::Ustc,
            github_mirror: GithubMirror::Direct,
            github_custom_mirror: String::new(),
            github_prefer_gh_cli: true,
            launch_at_startup: true,
            minimize_to_tray_on_close: true,
            models_dir: Some("D:\\models".to_owned()),
            models_download_dir: Some("D:\\models".to_owned()),
            download_sources: default_download_sources(),
            library_models: vec!["D:\\models\\demo.basalt".to_owned()],
            pinned_models: vec!["D:\\models\\demo.basalt".to_owned()],
            custom_launch_args: "serve --config basalt_config.json".to_owned(),
            app_auto_check_updates: true,
            app_auto_update: false,
            app_update_last_check_unix_ms: 1234,
            monitor_visible_columns: vec![
                true, false, true, true, true, true, true, true, true, false,
            ],
        };
        settings.save_to_path(&path).expect("save");
        let loaded = Settings::load_from_path(&path).expect("load");
        assert_eq!(loaded, settings);

        let raw = std::fs::read_to_string(&path).expect("read raw");
        assert!(raw.contains('\n'), "expected pretty printed json");
        assert!(raw.contains("\"theme\": \"dark\""), "got: {raw}");
    }

    #[test]
    fn missing_file_falls_back_to_defaults() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("absent.json");
        let loaded = Settings::load_from_path(&path).expect("load defaults");
        assert_eq!(loaded, Settings::default());
    }

    #[test]
    fn partial_json_uses_field_defaults() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("partial.json");
        std::fs::write(&path, "{\"gateway_port\": 15555}").expect("write");
        let loaded = Settings::load_from_path(&path).expect("load");
        assert_eq!(loaded.gateway_port, 15555);
        assert_eq!(loaded.theme, ThemeMode::Light);
        assert_eq!(loaded.language, Language::ZhCn);
        assert_eq!(loaded.scale_pct, 100);
        assert_eq!(loaded.monitor_visible_columns, vec![true; 10]);
    }

    #[test]
    fn monitor_column_visibility_normalizes_on_load() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("columns.json");
        std::fs::write(
            &path,
            r#"{"gateway_port":15554,"monitor_visible_columns":[false,false]}"#,
        )
        .expect("write");
        let loaded = Settings::load_from_path(&path).expect("load short list");
        assert_eq!(
            loaded.monitor_visible_columns,
            vec![false, false, true, true, true, true, true, true, true, true]
        );

        std::fs::write(
            &path,
            r#"{"gateway_port":15554,"monitor_visible_columns":[false,false,false,false,false,false,false,false,false,false]}"#,
        )
        .expect("write");
        let loaded = Settings::load_from_path(&path).expect("load all hidden");
        assert_eq!(loaded.monitor_visible_columns, vec![true; 10]);
    }

    #[test]
    fn scale_pct_is_clamped_on_load() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("clamp.json");
        std::fs::write(
            &path,
            r#"{"theme":"charcoal","language":"en","gateway_port":15554,"scale_pct":12}"#,
        )
        .expect("write");
        let loaded = Settings::load_from_path(&path).expect("load");
        assert_eq!(loaded.scale_pct, MIN_SCALE_PCT);

        std::fs::write(
            &path,
            r#"{"theme":"charcoal","language":"en","gateway_port":15554,"scale_pct":900}"#,
        )
        .expect("write");
        let loaded = Settings::load_from_path(&path).expect("load");
        assert_eq!(loaded.scale_pct, MAX_SCALE_PCT);
    }

    #[test]
    fn zero_port_is_rejected() {
        let settings = Settings {
            gateway_port: 0,
            ..Settings::default()
        };
        assert!(matches!(
            settings.validate(),
            Err(CoreError::InvalidPort(0))
        ));

        let dir = TempDir::new().expect("tempdir");
        let nested_path = settings_path(&dir);
        let err = settings
            .save_to_path(&nested_path)
            .expect_err("save should fail");
        assert!(matches!(err, CoreError::InvalidPort(0)), "got: {err:?}");
        assert!(!nested_path.exists(), "nothing should be written");

        let direct_path = dir.path().join("zero_port.json");
        std::fs::write(
            &direct_path,
            r#"{"theme":"light","language":"zh-CN","gateway_port":0,"scale_pct":100}"#,
        )
        .expect("write");
        let err = Settings::load_from_path(&direct_path).expect_err("load should fail");
        assert!(matches!(err, CoreError::InvalidPort(0)), "got: {err:?}");
    }

    #[test]
    fn malformed_json_is_reported() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("broken.json");
        std::fs::write(&path, "{ not json").expect("write");
        let err = Settings::load_from_path(&path).expect_err("load should fail");
        assert!(matches!(err, CoreError::Json(_)), "got: {err:?}");
    }
}
