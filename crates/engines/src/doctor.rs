//! Parser and runner for `basalt doctor --json` preflight reports.
//!
//! The engine writes a single JSON object to stdout describing machine checks. Unknown fields
//! are ignored so newer engines can add data without breaking preflight; a schema version other
//! than [`DOCTOR_SCHEMA_VERSION`] is rejected as an error.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Schema version of the `basalt doctor --json` report understood by this module.
pub const DOCTOR_SCHEMA_VERSION: u32 = 1;

/// Polling interval while waiting for the doctor process to exit.
const DOCTOR_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Python interpreter details reported by `basalt doctor`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorPython {
    /// Interpreter version string (e.g. `3.12.10`).
    pub version: String,
    /// Path to the interpreter executable.
    pub executable: String,
}

/// NVIDIA driver details reported by `basalt doctor`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorDriver {
    /// Driver version (e.g. `621.40`).
    pub name: String,
    /// CUDA version supported by the driver (e.g. `13.5`).
    pub cuda: String,
}

/// One GPU visible to the engine process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorGpu {
    /// `nvidia-smi` device index.
    pub index: u32,
    /// Marketing name of the card.
    pub name: String,
    /// Compute capability (e.g. `12.0`).
    pub arch: String,
    /// Video memory in MiB, or `None` when the driver library does not describe the card.
    pub vram_mib: Option<u64>,
}

/// cuBLAS library discovery details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorCublas {
    /// Whether the cuBLAS library could be loaded.
    pub found: bool,
    /// Resolved library path, when found.
    pub path: Option<String>,
    /// Library version string, when reported.
    pub version: Option<String>,
}

/// CUDA library section of the report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorCuda {
    /// cuBLAS details, or `None` when the check did not run.
    pub cublas: Option<DoctorCublas>,
}

/// System RAM totals reported by the engine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorRam {
    /// Total physical RAM in MiB.
    pub total_mib: u64,
    /// RAM the process can actually obtain in MiB.
    pub available_mib: u64,
}

/// Disk space details for the models folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorDisk {
    /// Folder whose free space was measured.
    pub path: String,
    /// Free bytes available in the folder.
    pub free_bytes: u64,
    /// Total bytes of the filesystem containing the folder.
    pub total_bytes: u64,
}

/// Outcome status of a single doctor check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DoctorCheckStatus {
    /// Check passed.
    Ok,
    /// Check passed with a warning.
    Warn,
    /// Check failed and blocks `basalt serve`.
    Fail,
}

/// One preflight check entry in report order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorCheck {
    /// Stable check identifier (e.g. `driver`, `cublas`, `ram`).
    pub id: String,
    /// Verdict for this check.
    pub status: DoctorCheckStatus,
    /// Human-readable line printed by `basalt doctor`.
    pub message: String,
}

/// Machine-readable report emitted by `basalt doctor --json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    /// Format version; must equal [`DOCTOR_SCHEMA_VERSION`].
    pub schema: u32,
    /// `true` when no check has status `fail`.
    pub ok: bool,
    /// Python interpreter details, when available.
    pub python: Option<DoctorPython>,
    /// NVIDIA driver details, or `None` when machine checks were skipped.
    pub driver: Option<DoctorDriver>,
    /// Visible GPUs, or `None` when machine checks were skipped.
    pub gpus: Option<Vec<DoctorGpu>>,
    /// CUDA library section, when available.
    pub cuda: Option<DoctorCuda>,
    /// RAM details, when available.
    pub ram: Option<DoctorRam>,
    /// Disk space details, or `None` when no models folder is known.
    pub disk: Option<DoctorDisk>,
    /// Checks in the order the engine evaluated them.
    pub checks: Vec<DoctorCheck>,
}

impl DoctorReport {
    /// Returns every check whose status is `fail`, in report order.
    pub fn failed_checks(&self) -> Vec<&DoctorCheck> {
        self.checks
            .iter()
            .filter(|check| check.status == DoctorCheckStatus::Fail)
            .collect()
    }

    /// Returns every check whose status is `warn`, in report order.
    pub fn warnings(&self) -> Vec<&DoctorCheck> {
        self.checks
            .iter()
            .filter(|check| check.status == DoctorCheckStatus::Warn)
            .collect()
    }

    /// Returns the check with the given `id`, if present.
    pub fn check(&self, id: &str) -> Option<&DoctorCheck> {
        self.checks.iter().find(|check| check.id == id)
    }

    /// Returns `true` when the report is ok and no check has status `fail`.
    pub fn is_ok(&self) -> bool {
        self.ok
            && !self
                .checks
                .iter()
                .any(|check| check.status == DoctorCheckStatus::Fail)
    }
}

/// Inputs for a `basalt doctor --json` invocation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DoctorRequest {
    /// Path to the Basalt engine executable.
    pub exe: PathBuf,
    /// Optional config file passed as `--config`.
    pub config: Option<PathBuf>,
    /// Optional model path; ignored when `config` is also set.
    pub model: Option<PathBuf>,
    /// Optional models folder used for disk-space checks.
    pub models_dir: Option<PathBuf>,
    /// Optional server port to probe.
    pub port: Option<u16>,
}

/// Builds the command-line arguments for `basalt doctor --json`.
///
/// `--config` and a positional model are mutually exclusive; when both are present in the
/// request, `config` takes precedence and the model path is omitted.
pub fn build_doctor_args(request: &DoctorRequest) -> Vec<String> {
    let mut args = vec!["doctor".to_owned(), "--json".to_owned()];
    if let Some(config) = &request.config {
        args.push("--config".to_owned());
        args.push(config.to_string_lossy().into_owned());
    } else if let Some(model) = &request.model {
        args.push(model.to_string_lossy().into_owned());
    }
    if let Some(models_dir) = &request.models_dir {
        args.push("--models-dir".to_owned());
        args.push(models_dir.to_string_lossy().into_owned());
    }
    if let Some(port) = request.port {
        args.push("--port".to_owned());
        args.push(port.to_string());
    }
    args
}

/// Result of a doctor invocation that either produced a report or proved unsupported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DoctorOutcome {
    /// A valid schema-1 report; `ok == false` is still a report, not an error.
    Report(Box<DoctorReport>),
    /// The engine exited non-zero without a valid report, meaning it predates `doctor --json`.
    Unsupported(UnsupportedDoctor),
}

/// Diagnostics captured when an engine does not support `doctor --json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnsupportedDoctor {
    /// Process exit code, when available.
    pub exit_code: Option<i32>,
    /// Raw standard output captured from the engine.
    pub stdout: String,
    /// Raw standard error captured from the engine.
    pub stderr: String,
}

/// Typed errors from running or parsing `basalt doctor --json`.
#[derive(Debug, thiserror::Error)]
pub enum DoctorError {
    /// The engine process could not be spawned.
    #[error("failed to start basalt doctor: {0}")]
    Spawn(#[source] std::io::Error),
    /// Waiting on the engine process failed.
    #[error("failed while waiting for basalt doctor: {0}")]
    Wait(#[source] std::io::Error),
    /// The engine did not exit before the timeout elapsed.
    #[error("basalt doctor timed out after {timeout:?}")]
    Timeout {
        /// Configured timeout.
        timeout: Duration,
        /// Raw standard output captured before the kill.
        stdout: String,
        /// Raw standard error captured before the kill.
        stderr: String,
    },
    /// The engine exited successfully but did not write a valid report.
    #[error("basalt doctor wrote invalid JSON to stdout: {source}")]
    InvalidJson {
        /// JSON or schema deserialization error.
        source: serde_json::Error,
        /// Process exit code, when available.
        exit_code: Option<i32>,
        /// Raw standard output.
        stdout: String,
        /// Raw standard error.
        stderr: String,
    },
    /// The report uses a schema version this module does not understand.
    #[error("basalt doctor report schema {found} is not supported (expected {expected})")]
    UnsupportedSchema {
        /// Schema version found in the report.
        found: u64,
        /// Schema version supported by this module.
        expected: u32,
        /// Process exit code, when available.
        exit_code: Option<i32>,
        /// Raw standard output.
        stdout: String,
        /// Raw standard error.
        stderr: String,
    },
}

/// Runs `basalt doctor --json` in the background and parses its report.
///
/// A non-zero exit without a valid report yields [`DoctorOutcome::Unsupported`] so callers
/// can fall back to the legacy launch flow. A valid report with `ok == false` is still
/// returned as [`DoctorOutcome::Report`].
pub fn run_doctor(
    request: &DoctorRequest,
    timeout: Duration,
) -> Result<DoctorOutcome, DoctorError> {
    let mut cmd = Command::new(&request.exe);
    cmd.args(build_doctor_args(request));
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_console_window(&mut cmd);

    let mut child = cmd.spawn().map_err(DoctorError::Spawn)?;
    let stdout_handle = spawn_reader(child.stdout.take());
    let stderr_handle = spawn_reader(child.stderr.take());

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let elapsed = started.elapsed();
                if elapsed >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    let stdout = join_reader(stdout_handle);
                    let stderr = join_reader(stderr_handle);
                    return Err(DoctorError::Timeout {
                        timeout,
                        stdout,
                        stderr,
                    });
                }
                let remaining = timeout.saturating_sub(elapsed);
                std::thread::sleep(remaining.min(DOCTOR_POLL_INTERVAL));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = join_reader(stdout_handle);
                let _ = join_reader(stderr_handle);
                return Err(DoctorError::Wait(err));
            }
        }
    };

    let stdout = join_reader(stdout_handle);
    let stderr = join_reader(stderr_handle);
    classify_doctor_output(status.success(), status.code(), stdout, stderr)
}

fn classify_doctor_output(
    success: bool,
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
) -> Result<DoctorOutcome, DoctorError> {
    match parse_report(&stdout) {
        Ok(report) => Ok(DoctorOutcome::Report(Box::new(report))),
        Err(ParseFailure::UnsupportedSchema(found)) => Err(DoctorError::UnsupportedSchema {
            found,
            expected: DOCTOR_SCHEMA_VERSION,
            exit_code,
            stdout,
            stderr,
        }),
        Err(ParseFailure::Invalid(source)) => {
            if success {
                Err(DoctorError::InvalidJson {
                    source,
                    exit_code,
                    stdout,
                    stderr,
                })
            } else {
                Ok(DoctorOutcome::Unsupported(UnsupportedDoctor {
                    exit_code,
                    stdout,
                    stderr,
                }))
            }
        }
    }
}

#[derive(Debug)]
enum ParseFailure {
    Invalid(serde_json::Error),
    UnsupportedSchema(u64),
}

fn parse_report(stdout: &str) -> Result<DoctorReport, ParseFailure> {
    let trimmed = stdout.trim_start_matches('\u{feff}').trim();
    let value: serde_json::Value = serde_json::from_str(trimmed).map_err(ParseFailure::Invalid)?;
    if let Some(found) = value.get("schema").and_then(serde_json::Value::as_u64)
        && found != u64::from(DOCTOR_SCHEMA_VERSION)
    {
        return Err(ParseFailure::UnsupportedSchema(found));
    }
    serde_json::from_value::<DoctorReport>(value).map_err(ParseFailure::Invalid)
}

fn spawn_reader<R: Read + Send + 'static>(pipe: Option<R>) -> JoinHandle<String> {
    std::thread::spawn(move || {
        let Some(mut pipe) = pipe else {
            return String::new();
        };
        let mut bytes = Vec::new();
        if let Err(err) = pipe.read_to_end(&mut bytes) {
            log::debug!("failed to read basalt doctor output pipe: {err}");
        }
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

fn join_reader(handle: JoinHandle<String>) -> String {
    handle.join().unwrap_or_default()
}

#[cfg(windows)]
fn hide_console_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console_window(_cmd: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    const OK_REPORT: &str = r#"{
        "schema": 1,
        "ok": true,
        "python": {"version": "3.12.10", "executable": "C:/basalt/.venv/Scripts/python.exe"},
        "driver": {"name": "621.40", "cuda": "13.5"},
        "gpus": [{"index": 0, "name": "RTX 5060 Ti", "arch": "12.0", "vram_mib": 16311}],
        "cuda": {"cublas": {"found": true, "path": "C:/CUDA/cublas64_13.dll", "version": "13.6.0"}},
        "ram": {"total_mib": 32556, "available_mib": 22334},
        "disk": {"path": "C:/models", "free_bytes": 227761209344, "total_bytes": 488420507648},
        "checks": [
            {"id": "driver", "status": "ok", "message": "the NVIDIA driver 621.40 (CUDA 13.5)"},
            {"id": "gpu", "status": "ok", "message": "GPU 0 RTX 5060 Ti (12.0)"},
            {"id": "cublas", "status": "ok", "message": "cuBLAS 13.6.0"},
            {"id": "ram", "status": "ok", "message": "RAM: 31 GiB total, 21 GiB available"},
            {"id": "python", "status": "ok", "message": "Python 3.12.10"}
        ],
        "future_field": {"ignored": true}
    }"#;

    const CUBLAS_FAIL_REPORT: &str = r#"{
        "schema": 1,
        "ok": false,
        "python": null,
        "driver": {"name": "621.40", "cuda": "13.5"},
        "gpus": [{"index": 0, "name": "RTX 5060 Ti", "arch": "12.0", "vram_mib": null}],
        "cuda": {"cublas": {"found": false, "path": null, "version": null}},
        "ram": {"total_mib": 32556, "available_mib": 22334},
        "disk": null,
        "checks": [
            {"id": "driver", "status": "ok", "message": "driver ok"},
            {"id": "cublas", "status": "fail", "message": "cuBLAS was not found; install CUDA 13"}
        ]
    }"#;

    const RAM_WARN_REPORT: &str = r#"{
        "schema": 1,
        "ok": true,
        "python": null,
        "driver": null,
        "gpus": null,
        "cuda": {"cublas": null},
        "ram": {"total_mib": 8192, "available_mib": 4096},
        "disk": null,
        "checks": [
            {"id": "ram", "status": "warn", "message": "RAM: 8 GiB total, 4 GiB available"},
            {"id": "python", "status": "ok", "message": "Python 3.12.10"}
        ]
    }"#;

    #[test]
    fn parses_ok_report_and_helpers() {
        let report = parse_report(OK_REPORT).expect("ok report");
        assert_eq!(report.schema, 1);
        assert!(report.is_ok());
        assert!(report.failed_checks().is_empty());
        assert!(report.warnings().is_empty());
        assert_eq!(
            report.check("driver").map(|c| c.status),
            Some(DoctorCheckStatus::Ok)
        );
        assert!(report.check("missing").is_none());
        assert_eq!(
            report.python.as_ref().map(|p| p.version.as_str()),
            Some("3.12.10")
        );
        assert_eq!(
            report.driver.as_ref().map(|d| d.name.as_str()),
            Some("621.40")
        );
        assert_eq!(report.gpus.as_ref().map(Vec::len), Some(1));
        assert_eq!(
            report
                .gpus
                .as_ref()
                .and_then(|g| g.first())
                .and_then(|g| g.vram_mib),
            Some(16311)
        );
        assert_eq!(
            report
                .cuda
                .as_ref()
                .and_then(|c| c.cublas.as_ref())
                .map(|c| c.found),
            Some(true)
        );
        assert_eq!(report.ram.as_ref().map(|r| r.available_mib), Some(22334));
        assert_eq!(
            report.disk.as_ref().map(|d| d.free_bytes),
            Some(227_761_209_344)
        );

        let roundtrip = serde_json::to_string(&report).expect("serialize");
        assert_eq!(parse_report(&roundtrip).expect("reparse"), report);
    }

    #[test]
    fn parses_cublas_fail_report_as_report_not_error() {
        let outcome =
            classify_doctor_output(false, Some(1), CUBLAS_FAIL_REPORT.to_owned(), String::new())
                .expect("report outcome");
        let DoctorOutcome::Report(report) = outcome else {
            panic!("expected report outcome");
        };
        assert!(!report.ok);
        assert!(!report.is_ok());
        assert!(report.python.is_none());
        assert!(report.disk.is_none());
        assert_eq!(
            report.check("cublas").map(|c| c.status),
            Some(DoctorCheckStatus::Fail)
        );
        assert!(report.warnings().is_empty());
        let failed = report.failed_checks();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].id, "cublas");
        let cublas = report
            .cuda
            .as_ref()
            .and_then(|c| c.cublas.as_ref())
            .expect("cublas section");
        assert!(!cublas.found);
        assert!(cublas.path.is_none());
        assert!(cublas.version.is_none());
    }

    #[test]
    fn parses_ram_warn_report() {
        let report = parse_report(RAM_WARN_REPORT).expect("warn report");
        assert!(report.ok);
        assert!(report.is_ok());
        assert!(report.failed_checks().is_empty());
        assert!(report.driver.is_none());
        assert!(report.gpus.is_none());
        assert!(report.cuda.as_ref().is_some_and(|c| c.cublas.is_none()));
        let warnings = report.warnings();
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].id, "ram");
        assert_eq!(warnings[0].status, DoctorCheckStatus::Warn);
    }

    #[test]
    fn rejects_invalid_json_and_missing_fields() {
        assert!(matches!(
            parse_report("not json"),
            Err(ParseFailure::Invalid(_))
        ));
        assert!(matches!(
            parse_report(r#"{"schema": 1, "ok": true}"#),
            Err(ParseFailure::Invalid(_))
        ));
    }

    #[test]
    fn rejects_mismatched_schema() {
        let report = r#"{"schema": 2, "ok": true, "checks": []}"#;
        match parse_report(report) {
            Err(ParseFailure::UnsupportedSchema(found)) => assert_eq!(found, 2),
            other => panic!("expected unsupported schema, got {other:?}"),
        }
    }

    #[test]
    fn classifies_unsupported_versus_real_failure() {
        let unsupported = classify_doctor_output(
            false,
            Some(2),
            "unknown command: doctor".to_owned(),
            "error: unexpected argument 'doctor'".to_owned(),
        )
        .expect("unsupported outcome");
        match unsupported {
            DoctorOutcome::Unsupported(info) => {
                assert_eq!(info.exit_code, Some(2));
                assert_eq!(info.stdout, "unknown command: doctor");
                assert_eq!(info.stderr, "error: unexpected argument 'doctor'");
            }
            DoctorOutcome::Report(_) => panic!("expected unsupported outcome"),
        }

        let invalid = classify_doctor_output(true, Some(0), "not json".to_owned(), String::new())
            .expect_err("invalid JSON on success must fail");
        assert!(matches!(invalid, DoctorError::InvalidJson { .. }));

        let schema = classify_doctor_output(
            false,
            Some(1),
            r#"{"schema": 3, "ok": false, "checks": []}"#.to_owned(),
            String::new(),
        )
        .expect_err("schema mismatch must fail");
        assert!(matches!(
            schema,
            DoctorError::UnsupportedSchema {
                found: 3,
                expected: 1,
                ..
            }
        ));
    }

    #[test]
    fn builds_args_for_all_option_combinations() {
        let base = DoctorRequest {
            exe: PathBuf::from("basalt.exe"),
            ..DoctorRequest::default()
        };
        assert_eq!(build_doctor_args(&base), vec!["doctor", "--json"]);

        let with_model = DoctorRequest {
            model: Some(PathBuf::from("model.basalt")),
            ..base.clone()
        };
        assert_eq!(
            build_doctor_args(&with_model),
            vec!["doctor", "--json", "model.basalt"]
        );

        let with_config = DoctorRequest {
            config: Some(PathBuf::from("settings.json")),
            ..base.clone()
        };
        assert_eq!(
            build_doctor_args(&with_config),
            vec!["doctor", "--json", "--config", "settings.json"]
        );

        let both_config_and_model = DoctorRequest {
            config: Some(PathBuf::from("settings.json")),
            model: Some(PathBuf::from("model.basalt")),
            models_dir: Some(PathBuf::from("models")),
            port: Some(18080),
            ..base.clone()
        };
        assert_eq!(
            build_doctor_args(&both_config_and_model),
            vec![
                "doctor",
                "--json",
                "--config",
                "settings.json",
                "--models-dir",
                "models",
                "--port",
                "18080",
            ]
        );

        let model_dir_port = DoctorRequest {
            model: Some(PathBuf::from("model.basalt")),
            models_dir: Some(PathBuf::from("models")),
            port: Some(8080),
            ..base
        };
        assert_eq!(
            build_doctor_args(&model_dir_port),
            vec![
                "doctor",
                "--json",
                "model.basalt",
                "--models-dir",
                "models",
                "--port",
                "8080",
            ]
        );
    }

    #[test]
    fn run_doctor_returns_spawn_error_for_missing_executable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let request = DoctorRequest {
            exe: dir.path().join("missing-basalt.exe"),
            ..DoctorRequest::default()
        };
        let err =
            run_doctor(&request, Duration::from_secs(1)).expect_err("missing executable must fail");
        assert!(
            matches!(err, DoctorError::Spawn(ref io) if io.kind() == std::io::ErrorKind::NotFound),
            "unexpected error: {err:?}"
        );
    }
}
