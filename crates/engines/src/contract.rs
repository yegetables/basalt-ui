//! Pure-describer inference engine contract.
//!
//! An [`Engine`] adapter owns no child process, no port, and no global mutable state. It answers
//! structured questions (`describe`, `capabilities`, `build_launch`) while [`crate::supervisor`]
//! owns the actual OS process lifecycle, Windows Job Object guard, health polling, and logs.

use std::path::{Path, PathBuf};

use basalt_core::launch::LaunchProfile;
use basalt_platform::hardware::HardwareSnapshot;

/// Stable engine identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EngineId {
    /// First-class Basalt inference engine (`jesdga95/basalt`).
    Basalt,
}

impl EngineId {
    /// Canonical lowercase identifier string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Basalt => "basalt",
        }
    }
}

/// Discovered engine executable on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineBuild {
    /// Engine family identifier.
    pub engine_id: EngineId,
    /// Absolute path to the engine executable (`basalt.exe`).
    pub executable: PathBuf,
    /// Human-readable version string if reported by `--version`.
    pub version: Option<String>,
}

/// Structural compatibility result. Estimates never block launch; only a proven `No` does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Compatibility {
    /// Confirmed compatible.
    Yes,
    /// Structurally incompatible (for example, unsupported model file extension).
    No(String),
    /// Unknown — allow the user to try and let the engine decide.
    Unknown,
}

/// Exact command line and readiness endpoint for launching an engine instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchSpec {
    /// Executable to spawn.
    pub executable: PathBuf,
    /// Command-line arguments (never invoked through a shell).
    pub args: Vec<String>,
    /// Working directory for the spawned process.
    pub working_dir: PathBuf,
    /// Assigned loopback port for the engine server.
    pub port: u16,
    /// Relative HTTP path polled for readiness (e.g. `/health`).
    pub health_path: String,
}

/// Typed errors returned by engine discovery, config generation, and supervision.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    /// Filesystem I/O failure.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// Core validation or profile error.
    #[error("core error: {0}")]
    Core(#[from] basalt_core::CoreError),

    /// No usable engine binary was found.
    #[error("basalt engine executable not found")]
    EngineNotFound,

    /// Model path does not exist or is not readable.
    #[error("model file not found: {0}")]
    ModelNotFound(PathBuf),

    /// Structural incompatibility prevented launch.
    #[error("incompatible launch configuration: {0}")]
    Incompatible(String),

    /// An engine instance is already running.
    #[error("an engine instance is already running")]
    AlreadyRunning,
}

/// Pure-describer trait implemented by each inference engine adapter.
pub trait Engine: Send + Sync {
    /// Returns the engine identifier.
    fn id(&self) -> EngineId;

    /// Checks structural compatibility for `model_path` on `hardware`.
    fn check_compatibility(&self, model_path: &Path, hardware: &HardwareSnapshot) -> Compatibility;

    /// Produces a [`LaunchSpec`] (writing any required runtime config under `run_dir`) for `port`.
    fn build_launch(
        &self,
        build: &EngineBuild,
        model_path: &Path,
        profile: &LaunchProfile,
        run_dir: &Path,
        port: u16,
    ) -> Result<LaunchSpec, EngineError>;
}
