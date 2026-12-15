//! Runner and parser for the Basalt 0.8.0 `--gpu-plan` dry-run memory plan.
//!
//! `basalt --model PACK --gpu-plan` opens a CUDA context on the planned cards, reads the
//! pack header, and prints one JSON line describing the memory layout the start would use.
//! No weights are read. Older engines either reject the flag (non-zero exit without JSON) or
//! answer without a `memory` section; both are surfaced as "plan unavailable" so callers can
//! fall back to heuristic estimates instead of failing.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Polling interval while waiting for the plan process to exit.
const GPU_PLAN_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// KV format support advertised by the engine's plan answer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuPlanKvSupport {
    /// KV values the model accepts.
    #[serde(default)]
    pub supported: Vec<String>,
    /// KV value the model defaults to.
    #[serde(default)]
    pub default: String,
    /// KV values the model marks experimental.
    #[serde(default)]
    pub experimental: Vec<String>,
}

/// Whether the planned start fits, needs RAM experts, or is refused.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuPlanVerdict {
    /// Starts with all routed experts on the cards.
    #[default]
    Fits,
    /// Starts with routed experts kept in RAM.
    Ram,
    /// The start refuses.
    No,
}

/// The model's routed experts and their total bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuPlanExpertTotals {
    /// Number of routed experts (0 for dense models).
    #[serde(default)]
    pub total: u64,
    /// Bytes the whole expert set occupies.
    #[serde(default)]
    pub bytes: u64,
}

/// KV memory block for one planned card.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuPlanKvMemory {
    /// Bytes the start backs at launch.
    #[serde(default)]
    pub bytes: u64,
    /// Bytes one more position adds.
    #[serde(default)]
    pub per_token: u64,
    /// Bytes for one slot's whole context.
    #[serde(default)]
    pub full: u64,
}

/// Routed experts placed on one planned card.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GpuPlanCardExperts {
    /// Experts on the card at start.
    #[serde(default)]
    pub count: u64,
    /// Experts on the card once the whole context is in use.
    #[serde(default)]
    pub full: u64,
    /// Bytes they occupy on the card.
    #[serde(default)]
    pub bytes: u64,
    /// Share of the whole expert set.
    #[serde(default)]
    pub share: f64,
}

/// One card's planned memory layout.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GpuPlanCardMemory {
    /// The start's CUDA device number (0 is the main card).
    #[serde(default)]
    pub device: u32,
    /// Its place in the plan's `cards` list.
    #[serde(default)]
    pub visible: u32,
    /// `main`, `peer`, or `split`.
    #[serde(default)]
    pub role: String,
    /// Free memory read before the start, in bytes.
    #[serde(default)]
    pub free: u64,
    /// Total memory of the card, in bytes.
    #[serde(default)]
    pub total: u64,
    /// Memory counted free by `--plan-reclaim-mib`, in bytes.
    #[serde(default)]
    pub reclaimed: u64,
    /// Memory the start keeps free on the card.
    #[serde(default)]
    pub reserve: u64,
    /// Dense weights and their copies.
    #[serde(default)]
    pub weights: u64,
    /// KV and recurrent state block.
    #[serde(default)]
    pub kv: GpuPlanKvMemory,
    /// Prompt and decode-window buffers.
    #[serde(default)]
    pub workspace: u64,
    /// Graphs, CUDA runtime, and first-request memory.
    #[serde(default)]
    pub runtime: u64,
    /// Image encoder memory.
    #[serde(default)]
    pub vision: u64,
    /// Routed experts on the card.
    #[serde(default)]
    pub experts: GpuPlanCardExperts,
    /// Everything the start takes on the card.
    #[serde(default)]
    pub used: u64,
}

/// The RAM side of the plan: expert tier, n-gram table, and pinned buffers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuPlanHostMemory {
    /// Routed experts no card holds once the whole context is in use.
    #[serde(default)]
    pub experts: u64,
    /// RAM that holds experts.
    #[serde(default)]
    pub expert_bytes: u64,
    /// `--ple-io` mode for models with an n-gram table.
    #[serde(default)]
    pub ple_mode: String,
    /// RAM the n-gram table takes.
    #[serde(default)]
    pub ple: u64,
    /// Other page-locked buffers.
    #[serde(default)]
    pub pinned: u64,
    /// Sum of the host blocks above.
    #[serde(default)]
    pub total: u64,
    /// RAM available before the start.
    #[serde(default)]
    pub available: u64,
}

/// Largest context one KV value can start with and keep fully resident.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuPlanLargestContext {
    /// Largest context that starts (0: none).
    #[serde(default)]
    pub starts: u64,
    /// Largest context that is verdict `fits` (0: none).
    #[serde(default)]
    pub fits: u64,
}

/// The `memory` section of a `--gpu-plan` answer.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GpuPlanMemory {
    /// The planned `--kv` value.
    #[serde(default)]
    pub kv: String,
    /// The planned context length.
    #[serde(default)]
    pub context: u64,
    /// Fit verdict for the planned start.
    #[serde(default)]
    pub verdict: GpuPlanVerdict,
    /// For verdict `no`, the start's own refusal words.
    #[serde(default)]
    pub why: String,
    /// The model's routed experts and their bytes.
    #[serde(default)]
    pub experts: GpuPlanExpertTotals,
    /// Each card in the start's order.
    #[serde(default)]
    pub cards: Vec<GpuPlanCardMemory>,
    /// The RAM side of the plan.
    #[serde(default)]
    pub host: GpuPlanHostMemory,
    /// Per-KV largest context that starts and fits.
    #[serde(default)]
    pub largest_context: BTreeMap<String, GpuPlanLargestContext>,
}

/// One JSON answer of `basalt --gpu-plan`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GpuPlanReport {
    /// Model architecture name.
    #[serde(default)]
    pub arch: String,
    /// Model display name.
    #[serde(default)]
    pub model: String,
    /// KV support block, when reported.
    #[serde(default)]
    pub kv: Option<GpuPlanKvSupport>,
    /// Context length the plan answered for.
    #[serde(default)]
    pub max_context: Option<u64>,
    /// GPU selection string.
    #[serde(default)]
    pub devices: String,
    /// Engine warning text, when any.
    #[serde(default)]
    pub warning: String,
    /// Engine error text, when any.
    #[serde(default)]
    pub error: String,
    /// The memory plan, or `None` for engines/models without a dry run.
    #[serde(default)]
    pub memory: Option<GpuPlanMemory>,
    /// Reason beside a `null` memory section.
    #[serde(default)]
    pub memory_reason: Option<String>,
}

/// Inputs for one `basalt --gpu-plan` invocation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GpuPlanRequest {
    /// Path to the Basalt engine executable.
    pub exe: PathBuf,
    /// Model pack to plan; without it the answer carries no memory section.
    pub model: Option<PathBuf>,
    /// Optional `--kv` value.
    pub kv: Option<String>,
    /// Optional `--max-context` override.
    pub max_context: Option<u32>,
    /// Optional `--gpu` selection (`0`, `0,1`, or `all`).
    pub gpu: Option<String>,
    /// Optional `--gpu-mode` (`peer`, `split`, `tensor`).
    pub gpu_mode: Option<String>,
    /// Optional `--gpu-share` list.
    pub gpu_share: Option<String>,
    /// Optional `--expert-cache` value.
    pub expert_cache: Option<String>,
    /// Optional `--kv-pool` value (`on`, `full`, or a token count).
    pub kv_pool: Option<String>,
}

/// Builds the CLI arguments for `request`, omitting empty optional fields.
///
/// Flag order follows the documented 0.8.0 shape
/// (`basalt --model PACK --kv ... --max-context N --gpu N --gpu-plan`); `--gpu-plan` always
/// comes last. Whitespace-only values count as absent.
#[must_use]
pub fn build_gpu_plan_args(request: &GpuPlanRequest) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    if let Some(model) = request.model.as_deref() {
        let text = model.to_string_lossy();
        if !text.trim().is_empty() {
            args.push("--model".to_owned());
            args.push(text.into_owned());
        }
    }
    for (flag, value) in [
        ("--kv", request.kv.as_deref()),
        ("--gpu", request.gpu.as_deref()),
        ("--gpu-mode", request.gpu_mode.as_deref()),
        ("--gpu-share", request.gpu_share.as_deref()),
        ("--expert-cache", request.expert_cache.as_deref()),
        ("--kv-pool", request.kv_pool.as_deref()),
    ] {
        if let Some(value) = value.map(str::trim).filter(|text| !text.is_empty()) {
            args.push(flag.to_owned());
            args.push(value.to_owned());
        }
    }
    if let Some(max_context) = request.max_context {
        args.push("--max-context".to_owned());
        args.push(max_context.to_string());
    }
    args.push("--gpu-plan".to_owned());
    args
}

/// A `--gpu-plan` answer whose JSON could not be read: the engine predates the flag.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnsupportedGpuPlan {
    /// Process exit code, when available.
    pub exit_code: Option<i32>,
    /// Raw standard output captured from the engine.
    pub stdout: String,
    /// Raw standard error captured from the engine.
    pub stderr: String,
}

/// Classified result of one `--gpu-plan` invocation.
#[derive(Clone, Debug, PartialEq)]
pub enum GpuPlanOutcome {
    /// The engine answered with a parseable plan (its memory section may still be `None`).
    Plan(Box<GpuPlanReport>),
    /// The engine predates `--gpu-plan`; callers fall back to heuristic estimates.
    Unsupported(UnsupportedGpuPlan),
}

/// Typed errors from running or parsing `basalt --gpu-plan`.
#[derive(Debug, thiserror::Error)]
pub enum GpuPlanError {
    /// The engine process could not be spawned.
    #[error("failed to start basalt --gpu-plan: {0}")]
    Spawn(#[source] std::io::Error),
    /// Waiting on the engine process failed.
    #[error("failed while waiting for basalt --gpu-plan: {0}")]
    Wait(#[source] std::io::Error),
    /// The engine did not exit before the timeout elapsed.
    #[error("basalt --gpu-plan timed out after {timeout:?}")]
    Timeout {
        /// Configured timeout.
        timeout: Duration,
        /// Raw standard output captured before the kill.
        stdout: String,
        /// Raw standard error captured before the kill.
        stderr: String,
    },
    /// The engine exited successfully but did not write a valid plan JSON.
    #[error("basalt --gpu-plan wrote invalid JSON to stdout: {source}")]
    InvalidJson {
        /// JSON deserialization error.
        source: serde_json::Error,
        /// Process exit code, when available.
        exit_code: Option<i32>,
        /// Raw standard output.
        stdout: String,
        /// Raw standard error.
        stderr: String,
    },
}

/// Runs `basalt --gpu-plan` and parses its report.
///
/// A non-zero exit without a valid JSON report yields [`GpuPlanOutcome::Unsupported`] so
/// callers can fall back to heuristic estimates. A valid report whose memory section is
/// `null` is still returned as [`GpuPlanOutcome::Plan`].
pub fn run_gpu_plan(
    request: &GpuPlanRequest,
    timeout: Duration,
) -> Result<GpuPlanOutcome, GpuPlanError> {
    let mut cmd = Command::new(&request.exe);
    cmd.args(build_gpu_plan_args(request));
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_console_window(&mut cmd);

    let mut child = cmd.spawn().map_err(GpuPlanError::Spawn)?;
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
                    return Err(GpuPlanError::Timeout {
                        timeout,
                        stdout,
                        stderr,
                    });
                }
                let remaining = timeout.saturating_sub(elapsed);
                std::thread::sleep(remaining.min(GPU_PLAN_POLL_INTERVAL));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = join_reader(stdout_handle);
                let _ = join_reader(stderr_handle);
                return Err(GpuPlanError::Wait(err));
            }
        }
    };

    let stdout = join_reader(stdout_handle);
    let stderr = join_reader(stderr_handle);
    classify_gpu_plan_output(status.success(), status.code(), stdout, stderr)
}

fn classify_gpu_plan_output(
    success: bool,
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
) -> Result<GpuPlanOutcome, GpuPlanError> {
    match parse_report(&stdout) {
        Ok(report) => Ok(GpuPlanOutcome::Plan(Box::new(report))),
        Err(source) => {
            if success {
                Err(GpuPlanError::InvalidJson {
                    source,
                    exit_code,
                    stdout,
                    stderr,
                })
            } else {
                Ok(GpuPlanOutcome::Unsupported(UnsupportedGpuPlan {
                    exit_code,
                    stdout,
                    stderr,
                }))
            }
        }
    }
}

fn parse_report(stdout: &str) -> Result<GpuPlanReport, serde_json::Error> {
    let trimmed = stdout.trim_start_matches('\u{feff}').trim();
    serde_json::from_str(trimmed)
}

fn spawn_reader<R: Read + Send + 'static>(pipe: Option<R>) -> JoinHandle<String> {
    std::thread::spawn(move || {
        let Some(mut pipe) = pipe else {
            return String::new();
        };
        let mut bytes = Vec::new();
        if let Err(err) = pipe.read_to_end(&mut bytes) {
            log::debug!("failed to read basalt gpu-plan output pipe: {err}");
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

    /// Trimmed real Basalt 0.8.0 answer captured on a 16 GB card (verdict `no`).
    const REAL_080_JSON: &str = r#"{
        "arch": "qwen4exp",
        "model": "Qwen4-35B-A3B",
        "community_kv": "",
        "quality_flags": "--spec 5 --adapt-swaps 0",
        "quality_window": "0",
        "lossy": "",
        "kv": {"supported": ["fp16", "int8", "nvfp4", "k8v4", "k8v5"], "default": "fp16", "experimental": ["k8v5"]},
        "spec": 8,
        "max_context": 4096,
        "devices": "0",
        "cards": [{"visible": 0, "token": "0", "smi": 0, "name": "RTX 5060 Ti"}],
        "mode": "",
        "shares": [],
        "notes": [],
        "warning": "",
        "error": "",
        "visible_count": 1,
        "memory": {
            "kv": "nvfp4",
            "context": 4096,
            "verdict": "no",
            "why": "--max-context 4096: its KV leaves the main card's expert cache 0 slots, a token needs 320",
            "experts": {"total": 10240, "bytes": 9216983040},
            "cards": [{
                "device": 0, "visible": 0, "role": "main",
                "free": 771485696, "total": 17074749440, "reclaimed": 0, "reserve": 734003200,
                "weights": 2732589056,
                "kv": {"bytes": 103492608, "per_token": 7300, "full": 103492608},
                "workspace": 235502680, "runtime": 76562800, "vision": 0,
                "experts": {"count": 0, "full": 0, "bytes": 0, "share": 0.0},
                "used": 3148147144
            }],
            "host": {"experts": 10240, "expert_bytes": 9216983040, "ple_mode": "direct", "ple": 0, "pinned": 794624000, "total": 10011607040, "available": 5914157056},
            "largest_context": {
                "fp16": {"starts": 0, "fits": 0},
                "int8": {"starts": 0, "fits": 0},
                "nvfp4": {"starts": 0, "fits": 0},
                "k8v4": {"starts": 0, "fits": 0},
                "k8v5": {"starts": 0, "fits": 0}
            }
        },
        "future_field": {"ignored": true}
    }"#;

    /// The documented 0.8.0 memory section shape (verdict `ram`).
    const DOC_RAM_JSON: &str = r#"{
        "memory": {
            "kv": "int8", "context": 262144, "verdict": "ram", "why": "",
            "experts": {"total": 10240, "bytes": 18119557120},
            "cards": [{
                "device": 0, "visible": 1, "role": "main",
                "free": 16516710400, "total": 16660430848, "reserve": 570425344,
                "weights": 2732589056,
                "kv": {"bytes": 123153408, "per_token": 12100, "full": 3245534208},
                "workspace": 235979936, "runtime": 494385984, "vision": 0,
                "experts": {"count": 6984, "full": 5219, "bytes": 12359780352, "share": 0.682},
                "used": 15945888736
            }],
            "host": {"experts": 5021, "expert_bytes": 18119557120, "ple_mode": "direct", "ple": 0, "pinned": 1264386048, "total": 19383943168, "available": 122246189056},
            "largest_context": {"fp16": {"starts": 537600, "fits": 0}, "int8": {"starts": 977920, "fits": 0}}
        }
    }"#;

    /// A `fits` verdict with the whole expert set resident.
    const FITS_JSON: &str = r#"{
        "memory": {
            "kv": "int8", "context": 32768, "verdict": "fits", "why": "",
            "experts": {"total": 128, "bytes": 268435456},
            "cards": [{
                "device": 0, "visible": 0, "role": "main",
                "free": 15000000000, "total": 17000000000, "reserve": 500000000,
                "weights": 2000000000,
                "kv": {"bytes": 100000000, "per_token": 3000, "full": 100000000},
                "workspace": 200000000, "runtime": 400000000, "vision": 0,
                "experts": {"count": 128, "full": 128, "bytes": 268435456, "share": 1.0},
                "used": 3200000000
            }],
            "host": {"experts": 0, "expert_bytes": 0, "ple_mode": "direct", "ple": 0, "pinned": 100000000, "total": 100000000, "available": 30000000000},
            "largest_context": {"int8": {"starts": 262144, "fits": 131072}}
        }
    }"#;

    /// Engines and models without a dry run answer `"memory": null` plus a reason.
    const NULL_MEMORY_JSON: &str = r#"{
        "arch": "qwen35",
        "model": "Qwen3.8-27B",
        "memory": null,
        "memory_reason": "peer mode is not covered by the dry run",
        "warning": "",
        "error": ""
    }"#;

    /// Basalt 0.7.x accepts `--gpu-plan` but reports no memory section at all.
    const LEGACY_073_JSON: &str = r#"{
        "arch": "qwen4exp",
        "model": "Qwen4-35B-A3B",
        "spec": 8,
        "max_context": 8192,
        "devices": "0",
        "cards": [{"visible": 0, "token": "0", "smi": 0, "name": "RTX 5060 Ti"}],
        "mode": "",
        "shares": [],
        "notes": [],
        "warning": "",
        "error": "",
        "visible_count": 1
    }"#;

    #[test]
    fn parses_real_080_report_with_no_verdict() {
        let report = parse_report(REAL_080_JSON).expect("real 0.8.0 report");
        assert_eq!(report.arch, "qwen4exp");
        assert_eq!(report.kv.as_ref().map(|kv| kv.supported.len()), Some(5));
        let memory = report.memory.as_ref().expect("memory section");
        assert_eq!(memory.verdict, GpuPlanVerdict::No);
        assert_eq!(memory.kv, "nvfp4");
        assert_eq!(memory.context, 4096);
        assert!(memory.why.starts_with("--max-context 4096"));
        assert_eq!(memory.experts.total, 10240);
        let card = memory.cards.first().expect("card");
        assert_eq!(card.role, "main");
        assert_eq!(card.reclaimed, 0);
        assert_eq!(card.kv.per_token, 7300);
        assert_eq!(card.experts.count, 0);
        assert_eq!(memory.host.experts, 10240);
        assert_eq!(memory.largest_context.len(), 5);
        assert_eq!(
            memory.largest_context["int8"],
            GpuPlanLargestContext { starts: 0, fits: 0 }
        );

        let roundtrip = serde_json::to_string(&report).expect("serialize");
        assert_eq!(parse_report(&roundtrip).expect("reparse"), report);
    }

    #[test]
    fn parses_documented_ram_verdict() {
        let report = parse_report(DOC_RAM_JSON).expect("doc ram report");
        let memory = report.memory.as_ref().expect("memory section");
        assert_eq!(memory.verdict, GpuPlanVerdict::Ram);
        assert_eq!(memory.why, "");
        let card = memory.cards.first().expect("card");
        assert!((card.experts.share - 0.682).abs() < 1e-9);
        assert_eq!(memory.largest_context["int8"].starts, 977_920);
    }

    #[test]
    fn parses_fits_verdict() {
        let report = parse_report(FITS_JSON).expect("fits report");
        let memory = report.memory.as_ref().expect("memory section");
        assert_eq!(memory.verdict, GpuPlanVerdict::Fits);
        assert_eq!(memory.host.experts, 0);
        assert_eq!(memory.largest_context["int8"].fits, 131_072);
    }

    #[test]
    fn null_memory_keeps_reason_without_crashing() {
        let report = parse_report(NULL_MEMORY_JSON).expect("null memory report");
        assert!(report.memory.is_none());
        assert_eq!(
            report.memory_reason.as_deref(),
            Some("peer mode is not covered by the dry run")
        );
    }

    #[test]
    fn legacy_073_answer_parses_without_memory_section() {
        let report = parse_report(LEGACY_073_JSON).expect("legacy report");
        assert!(report.memory.is_none());
        assert!(report.memory_reason.is_none());
        assert!(report.kv.is_none());
        assert_eq!(report.max_context, Some(8192));
    }

    #[test]
    fn tolerates_unknown_and_missing_fields() {
        let report = parse_report(r#"{"memory": null}"#).expect("sparse report");
        assert!(report.memory.is_none());
        assert!(report.arch.is_empty());
        assert!(report.memory_reason.is_none());
    }

    #[test]
    fn builds_args_for_all_option_combinations() {
        let base = GpuPlanRequest {
            exe: PathBuf::from("basalt.exe"),
            ..GpuPlanRequest::default()
        };
        assert_eq!(build_gpu_plan_args(&base), vec!["--gpu-plan"]);

        let full = GpuPlanRequest {
            exe: PathBuf::from("basalt.exe"),
            model: Some(PathBuf::from("D:/models/pack.basalt")),
            kv: Some("nvfp4".to_owned()),
            max_context: Some(256_000),
            gpu: Some("0,1".to_owned()),
            gpu_mode: Some("peer".to_owned()),
            gpu_share: Some("3,1".to_owned()),
            expert_cache: Some("auto".to_owned()),
            kv_pool: Some("full".to_owned()),
        };
        assert_eq!(
            build_gpu_plan_args(&full),
            vec![
                "--model",
                "D:/models/pack.basalt",
                "--kv",
                "nvfp4",
                "--gpu",
                "0,1",
                "--gpu-mode",
                "peer",
                "--gpu-share",
                "3,1",
                "--expert-cache",
                "auto",
                "--kv-pool",
                "full",
                "--max-context",
                "256000",
                "--gpu-plan",
            ]
        );

        let blank = GpuPlanRequest {
            exe: PathBuf::from("basalt.exe"),
            model: Some(PathBuf::from("  ")),
            kv: Some("   ".to_owned()),
            expert_cache: Some(String::new()),
            ..GpuPlanRequest::default()
        };
        assert_eq!(build_gpu_plan_args(&blank), vec!["--gpu-plan"]);
    }

    #[test]
    fn classifies_unsupported_versus_invalid_json() {
        let unsupported = classify_gpu_plan_output(
            false,
            Some(2),
            String::new(),
            "error: unexpected argument '--gpu-plan'".to_owned(),
        )
        .expect("unsupported outcome");
        match unsupported {
            GpuPlanOutcome::Unsupported(info) => {
                assert_eq!(info.exit_code, Some(2));
                assert!(info.stderr.contains("unexpected argument"));
            }
            GpuPlanOutcome::Plan(_) => panic!("expected unsupported outcome"),
        }

        let invalid = classify_gpu_plan_output(true, Some(0), "not json".to_owned(), String::new())
            .expect_err("invalid JSON on success must fail");
        assert!(matches!(invalid, GpuPlanError::InvalidJson { .. }));

        let plan =
            classify_gpu_plan_output(true, Some(0), LEGACY_073_JSON.to_owned(), String::new())
                .expect("legacy plan outcome");
        assert!(matches!(plan, GpuPlanOutcome::Plan(_)));
    }

    #[test]
    fn verdict_deserializes_lowercase_wire_values() {
        for (json, expected) in [
            (r#""fits""#, GpuPlanVerdict::Fits),
            (r#""ram""#, GpuPlanVerdict::Ram),
            (r#""no""#, GpuPlanVerdict::No),
        ] {
            let verdict: GpuPlanVerdict = serde_json::from_str(json).expect("verdict");
            assert_eq!(verdict, expected);
        }
        let err = serde_json::from_str::<GpuPlanVerdict>(r#""maybe""#).unwrap_err();
        assert!(err.to_string().contains("maybe"));
    }
}
