//! Platform integration helpers for Basalt UI: portable-first directory resolution (`profile/`
//! and `data/` beside the executable), hardware probing, Windows Job Object process guards,
//! native taskbar progress indication, single-instance enforcement, and named background thread
//! spawning.

pub mod dialog;
pub mod hardware;
pub mod job;
pub mod net;
pub mod single_instance;
pub mod taskbar;
pub mod time;
pub mod tray;

/// Errors produced by `basalt-platform`.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PlatformError {
    /// No writable portable root or OS fallback directory could be resolved.
    #[error("unable to resolve application directory: {0}")]
    DirUnavailable(&'static str),
}

/// Portable-first filesystem locations used by Basalt UI.
///
/// Layout beside `basalt-ui.exe` (neither `profile/` nor `data/` is ever shipped in release
/// archives, so extracting a new release over an existing folder preserves user configuration
/// and downloaded assets):
///
/// - `<root>/profile/` — cross-version user configuration (`settings.json`, `params/*.launch.json`)
/// - `<root>/data/` — mutable runtime assets (`engines/`, `models/`, `logs/`)
pub mod paths {
    use std::path::{Path, PathBuf};

    use super::PlatformError;

    const APP_DIR: &str = "BasaltUI";
    const ENV_HOME: &str = "BASALT_UI_HOME";

    fn env_path(key: &str) -> Option<PathBuf> {
        std::env::var_os(key)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    }

    fn os_fallback_root() -> Option<PathBuf> {
        #[cfg(windows)]
        {
            env_path("LOCALAPPDATA").map(|dir| dir.join(APP_DIR))
        }
        #[cfg(not(windows))]
        {
            env_path("XDG_DATA_HOME")
                .or_else(|| env_path("HOME").map(|home| home.join(".local").join("share")))
                .map(|dir| dir.join(APP_DIR))
        }
    }

    fn exe_parent_dir() -> Option<PathBuf> {
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
    }

    /// Probes whether `dir` can be written to without leaving any file behind.
    fn is_dir_writable(dir: &Path) -> bool {
        if !dir.is_dir() {
            return false;
        }
        let probe = dir.join(format!(".basalt-write-probe-{}", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
        {
            Ok(file) => {
                drop(file);
                let _ = std::fs::remove_file(&probe);
                true
            }
            Err(_) => false,
        }
    }

    /// Resolves the portable root directory given explicit inputs (pure helper for testability).
    fn resolve_root<F>(
        env_home: Option<PathBuf>,
        exe_dir: Option<PathBuf>,
        fallback_dir: Option<PathBuf>,
        is_writable: F,
    ) -> Result<PathBuf, PlatformError>
    where
        F: Fn(&Path) -> bool,
    {
        if let Some(home) = env_home {
            return Ok(home);
        }
        if let Some(dir) = exe_dir
            && is_writable(&dir)
        {
            return Ok(dir);
        }
        fallback_dir.ok_or(PlatformError::DirUnavailable(
            "executable directory is not writable and no OS fallback directory is set",
        ))
    }

    /// Returns the root folder holding sibling `profile/` and `data/` directories.
    ///
    /// Resolution order:
    /// 1. `BASALT_UI_HOME` environment variable (if set and non-empty).
    /// 2. Directory containing the running executable (when writable — portable default).
    /// 3. OS per-user fallback (`%LOCALAPPDATA%\BasaltUI` on Windows) when the executable directory
    ///    is read-only.
    pub fn portable_root() -> Result<PathBuf, PlatformError> {
        resolve_root(
            env_path(ENV_HOME),
            exe_parent_dir(),
            os_fallback_root(),
            is_dir_writable,
        )
    }

    /// Returns `<root>/profile`, holding cross-version user configuration files.
    pub fn profile_dir() -> Result<PathBuf, PlatformError> {
        portable_root().map(|root| root.join("profile"))
    }

    /// Returns `<root>/profile/params`, holding per-model `.launch.json` profiles.
    pub fn params_dir() -> Result<PathBuf, PlatformError> {
        profile_dir().map(|dir| dir.join("params"))
    }

    /// Returns `<root>/profile/configs`, holding user-edited Basalt JSON config files.
    pub fn configs_dir() -> Result<PathBuf, PlatformError> {
        profile_dir().map(|dir| dir.join("configs"))
    }

    /// Returns `<root>/profile/settings.json`.
    pub fn settings_file() -> Result<PathBuf, PlatformError> {
        profile_dir().map(|dir| dir.join("settings.json"))
    }

    /// Returns `<root>/profile/presets.json`, holding per-model launch presets.
    pub fn presets_file() -> Result<PathBuf, PlatformError> {
        profile_dir().map(|dir| dir.join("presets.json"))
    }

    /// Returns `<root>/profile/downloads.json`, holding persistent model download manager tasks.
    pub fn downloads_file() -> Result<PathBuf, PlatformError> {
        profile_dir().map(|dir| dir.join("downloads.json"))
    }

    /// Returns `<root>/data`, holding engines, local models, and logs.
    pub fn data_dir() -> Result<PathBuf, PlatformError> {
        portable_root().map(|root| root.join("data"))
    }

    /// Returns `<root>/data/engines`, holding downloaded or bundled inference engines.
    pub fn engines_dir() -> Result<PathBuf, PlatformError> {
        data_dir().map(|dir| dir.join("engines"))
    }

    /// Returns `<root>/data/models`, the default local model library directory.
    pub fn models_dir() -> Result<PathBuf, PlatformError> {
        data_dir().map(|dir| dir.join("models"))
    }

    /// Returns `<root>/data/logs`, holding application and engine process logs.
    pub fn logs_dir() -> Result<PathBuf, PlatformError> {
        data_dir().map(|dir| dir.join("logs"))
    }

    /// Returns `<root>/data/runtime.json`, recording a running engine lease for seamless UI handoff.
    pub fn runtime_file() -> Result<PathBuf, PlatformError> {
        data_dir().map(|dir| dir.join("runtime.json"))
    }

    /// Returns `<root>/data/tools`, holding optional portable helper binaries such as `uv.exe`.
    pub fn tools_dir() -> Result<PathBuf, PlatformError> {
        data_dir().map(|dir| dir.join("tools"))
    }

    /// Returns `<root>/data/tools/uv.exe` (or `uv` on non-Windows).
    pub fn bundled_uv_exe() -> Result<PathBuf, PlatformError> {
        let name = if cfg!(windows) { "uv.exe" } else { "uv" };
        tools_dir().map(|dir| dir.join(name))
    }

    /// Returns `<root>/data/tools/hfd.sh` for the lightweight HF Mirror downloader script.
    pub fn bundled_hfd_script() -> Result<PathBuf, PlatformError> {
        tools_dir().map(|dir| dir.join("hfd.sh"))
    }

    #[cfg(test)]
    pub(crate) fn resolve_root_for_test<F>(
        env_home: Option<PathBuf>,
        exe_dir: Option<PathBuf>,
        fallback_dir: Option<PathBuf>,
        is_writable: F,
    ) -> Result<PathBuf, PlatformError>
    where
        F: Fn(&Path) -> bool,
    {
        resolve_root(env_home, exe_dir, fallback_dir, is_writable)
    }
}

/// Spawns a named background OS thread running `f`.
///
/// Spawn failures are logged via [`log::error!`] so UI callers remain non-blocking.
pub fn spawn_thread(name: impl Into<String>, f: impl FnOnce() + Send + 'static) {
    let name = name.into();
    match std::thread::Builder::new().name(name.clone()).spawn(f) {
        Ok(_handle) => log::debug!("spawned background thread {name}"),
        Err(err) => log::error!("failed to spawn background thread {name}: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::mpsc;

    use super::paths::{
        configs_dir, data_dir, engines_dir, logs_dir, models_dir, params_dir, portable_root,
        presets_file, profile_dir, resolve_root_for_test, runtime_file, settings_file, tools_dir,
    };
    use super::{PlatformError, spawn_thread};

    #[test]
    fn profile_and_data_are_siblings_under_portable_root() {
        let root = portable_root().expect("portable root");
        let profile = profile_dir().expect("profile dir");
        let data = data_dir().expect("data dir");

        assert_eq!(profile, root.join("profile"));
        assert_eq!(data, root.join("data"));
        assert_eq!(
            settings_file().expect("settings file"),
            profile.join("settings.json")
        );
        assert_eq!(
            presets_file().expect("presets file"),
            profile.join("presets.json")
        );
        assert_eq!(params_dir().expect("params dir"), profile.join("params"));
        assert_eq!(configs_dir().expect("configs dir"), profile.join("configs"));
        assert_eq!(engines_dir().expect("engines dir"), data.join("engines"));
        assert_eq!(models_dir().expect("models dir"), data.join("models"));
        assert_eq!(logs_dir().expect("logs dir"), data.join("logs"));
        assert_eq!(
            runtime_file().expect("runtime file"),
            data.join("runtime.json")
        );
        assert_eq!(tools_dir().expect("tools dir"), data.join("tools"));
    }

    #[test]
    fn root_resolution_priority_prefers_env_then_writable_exe_then_fallback() {
        let env = PathBuf::from("env-root");
        let exe = PathBuf::from("exe-root");
        let fallback = PathBuf::from("fallback-root");

        // 1. Explicit env override always wins.
        let resolved = resolve_root_for_test(
            Some(env.clone()),
            Some(exe.clone()),
            Some(fallback.clone()),
            |_| true,
        )
        .expect("env wins");
        assert_eq!(resolved, env);

        // 2. Writable executable directory is the portable default.
        let resolved =
            resolve_root_for_test(None, Some(exe.clone()), Some(fallback.clone()), |_| true)
                .expect("writable exe dir wins");
        assert_eq!(resolved, exe);

        // 3. Read-only executable directory falls back to OS per-user dir.
        let resolved =
            resolve_root_for_test(None, Some(exe.clone()), Some(fallback.clone()), |_| false)
                .expect("fallback used");
        assert_eq!(resolved, fallback);

        // 4. Neither writable nor fallback yields a typed error.
        let err = resolve_root_for_test(None, Some(exe), None, |_| false)
            .expect_err("should fail without fallback");
        assert!(matches!(err, PlatformError::DirUnavailable(_)));
    }

    #[test]
    fn spawn_thread_runs_closure() {
        let (tx, rx) = mpsc::channel();
        spawn_thread("basalt-test-worker", move || {
            tx.send(42_u8).expect("send");
        });
        assert_eq!(rx.recv().expect("closure ran"), 42);
    }
}
