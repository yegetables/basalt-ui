//! External CLI toolchain detection (`gh`, `uv`, `uvx`, `git_bash`, `hf`, `hfd`, `aria2c`,
//! `modelscope`), `uvx` ephemeral fallback routing, lightweight `hfd.sh` installation, and
//! priority-ordered streaming CLI model downloader.
//!
//! Policy:
//! - Never permanently install missing Python CLIs (`hf`, `modelscope`) into the user's system;
//!   prefer ephemeral execution via `uvx` when available.
//! - On Windows, WSL `bash.exe` (`System32\bash.exe`, `SysWOW64\bash.exe`, `WindowsApps\bash.exe`)
//!   is explicitly blacklisted. Non-WSL Git Bash is discovered from the user's installed `git`
//!   first, then non-WSL `PATH` entries, then standard Git installation directories.
//! - `hfd.sh` is a single lightweight shell script and may be auto-downloaded into `data/tools/hfd.sh`.
//!   Users may have renamed it (`hfd`, `hfd.sh`, `hfd.cmd`), so detection verifies `--help`.
//! - `aria2c` is never auto-installed; when missing, fallback plans explicitly report that `aria2c`
//!   was not found.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use basalt_core::{DownloadSourceKind, DownloadSourcePref};

#[cfg(not(windows))]
use crate::python_env::find_executable_in_path;
use crate::python_env::resolve_uv;

/// Official HF Mirror URL for the lightweight `hfd.sh` downloader script.
pub const HFD_SCRIPT_URL: &str = "https://hf-mirror.com/hfd/hfd.sh";

/// GitHub Personal Access Token creation page opened in the user's browser.
pub const GITHUB_CREATE_TOKEN_URL: &str =
    "https://github.com/settings/tokens/new?scopes=repo,read:org&description=basalt-ui";

/// Hugging Face Read Access Token creation page opened in the user's browser.
pub const HF_CREATE_TOKEN_URL: &str = "https://huggingface.co/settings/tokens/new?tokenType=read";

/// Authentication state reported by `gh` or `hf` CLI (never stores or exposes raw tokens).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliAuthStatus {
    /// Authenticated with a sanitized status summary (e.g. account name).
    Authenticated {
        /// Safe non-secret summary line from the CLI.
        summary: String,
    },
    /// CLI is usable, but the user has not logged in yet.
    NotAuthenticated {
        /// Optional non-secret diagnostic hint from the CLI.
        detail: Option<String>,
    },
    /// CLI is not available on this machine (e.g. `gh` is not installed and cannot run via `uvx`).
    Unavailable {
        /// Explanation of why auth status cannot be checked.
        reason: String,
    },
}

/// Availability state of an external CLI tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolAvailability {
    /// Directly installed and callable via `command` / `path`.
    Installed {
        /// Command name or resolved file path.
        location: String,
        /// Optional clean version or help summary.
        detail: Option<String>,
    },
    /// Not installed directly, but runnable ephemerally via `uvx` without permanent installation.
    ViaUvx {
        /// Resolved `uvx` executable path.
        uvx_path: String,
        /// Ephemeral `uvx` invocation command preview (e.g. `uvx --from huggingface_hub hf`).
        command: String,
    },
    /// Neither installed nor available via `uvx`.
    Missing,
}

impl ToolAvailability {
    /// Returns `true` if the tool can be invoked either directly or via `uvx`.
    #[must_use]
    pub const fn is_usable(&self) -> bool {
        !matches!(self, Self::Missing)
    }
}

/// Complete snapshot of download & mirror CLI tools detected on this machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolchainReport {
    /// GitHub CLI (`gh`).
    pub gh: ToolAvailability,
    /// `uv` package/venv runner.
    pub uv: ToolAvailability,
    /// `uvx` ephemeral tool runner.
    pub uvx: ToolAvailability,
    /// Non-WSL Bash interpreter (Git Bash on Windows; `/bin/bash` or `bash` on Unix).
    pub git_bash: ToolAvailability,
    /// Hugging Face CLI (`hf`, or ephemeral `uvx --from huggingface_hub hf`).
    pub hf: ToolAvailability,
    /// `hfd.sh` script (`hfd.cmd` / `hfd.sh` on PATH / `data/tools/hfd.sh`, verified via `--help`).
    pub hfd: ToolAvailability,
    /// Present on Windows when `hfd.sh` was found on disk but no non-WSL Git Bash is available.
    pub hfd_script_without_bash: Option<PathBuf>,
    /// `aria2c` multi-connection downloader (never auto-installed).
    pub aria2c: ToolAvailability,
    /// ModelScope CLI (`modelscope`, or ephemeral `uvx modelscope`).
    pub modelscope: ToolAvailability,
    /// GitHub CLI (`gh auth status`) authentication state.
    pub gh_auth: CliAuthStatus,
    /// Hugging Face CLI (`hf auth whoami` / ephemeral `uvx`) authentication state.
    pub hf_auth: CliAuthStatus,
}

/// Selected model download source for fallback-aware tool planning.
pub type ModelDownloadSource = DownloadSourceKind;

/// Resolved download execution strategy with an explicit fallback explanation whenever the
/// preferred CLI tool was unavailable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadPlan {
    /// Chosen runner label (e.g. `hfd.sh + aria2c`, `uvx hf`, `builtin HTTP`).
    pub runner: String,
    /// Explicit human-readable explanation if a preferred CLI was missing and triggered fallback.
    pub fallback_reason: Option<String>,
}

/// Explicit downloader override chosen by the user in the download confirmation sheet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PreferredDownloader {
    /// Automatically pick the best available CLI tool for each source.
    #[default]
    Auto,
    /// Prefer `hfd.sh + aria2c` (multi-connection single-file resume).
    HfdAria2c,
    /// Prefer `hf` CLI (or ephemeral `uvx --from huggingface_hub hf`).
    HfCli,
    /// Prefer `modelscope` CLI (or ephemeral `uvx modelscope`).
    ModelScopeCli,
}

/// Parameters for executing a priority-ordered CLI model download.
#[derive(Clone, Debug)]
pub struct CliDownloadRequest {
    /// Repository ID (`owner/repo`, e.g. `SC117/Qwen4-35B-A3B-abliterated-Basalt`).
    pub repo_id: String,
    /// Selected files to include; empty downloads the entire repository.
    pub include_files: Vec<String>,
    /// Target `--local-dir` directory (`<models_download_dir>/<owner>-<repo>` or `<owner>/<repo>`).
    pub local_dir: PathBuf,
    /// Enabled/ordered sources to try in priority order.
    pub sources: Vec<DownloadSourcePref>,
    /// Explicit downloader choice (`Auto` uses the recommended runner per source).
    pub preferred_downloader: PreferredDownloader,
}

/// Outcome of a completed CLI model download.
#[derive(Clone, Debug)]
pub struct CliDownloadResult {
    /// Source that succeeded.
    pub source: DownloadSourceKind,
    /// Runner description that executed the download.
    pub runner: String,
    /// Destination directory containing the downloaded files.
    pub local_dir: PathBuf,
}

/// Probes all relevant CLI tools off the UI thread.
#[must_use]
pub fn probe_toolchain(
    user_uv_path: Option<&str>,
    bundled_uv_path: Option<&Path>,
    bundled_hfd_path: Option<&Path>,
) -> ToolchainReport {
    let gh = probe_command_version("gh", &["--version"]);

    let uv = match resolve_uv(user_uv_path, bundled_uv_path) {
        Some(loc) => {
            let ver = probe_path_version_line(&loc.path, &["--version"]);
            ToolAvailability::Installed {
                location: loc.path.to_string_lossy().into_owned(),
                detail: ver,
            }
        }
        None => ToolAvailability::Missing,
    };

    let uvx = probe_uvx(&uv);
    let uvx_loc = match &uvx {
        ToolAvailability::Installed { location, .. } => Some(location.clone()),
        _ => None,
    };

    let git_bash = probe_non_wsl_bash();
    let (hfd, hfd_script_without_bash) = probe_hfd(bundled_hfd_path, &git_bash);
    let aria2c = probe_command_version("aria2c", &["--version"]);

    let hf = match probe_command_version("hf", &["--version"]) {
        installed @ ToolAvailability::Installed { .. } => installed,
        _ => match &uvx_loc {
            Some(p) => ToolAvailability::ViaUvx {
                uvx_path: p.clone(),
                command: "uvx --from huggingface_hub hf".to_owned(),
            },
            None => ToolAvailability::Missing,
        },
    };

    let modelscope = match probe_command_version("modelscope", &["--version"]) {
        installed @ ToolAvailability::Installed { .. } => installed,
        _ => match &uvx_loc {
            Some(p) => ToolAvailability::ViaUvx {
                uvx_path: p.clone(),
                command: "uvx modelscope".to_owned(),
            },
            None => ToolAvailability::Missing,
        },
    };

    let gh_auth = probe_gh_auth(&gh);
    let hf_auth = probe_hf_auth(&hf);

    ToolchainReport {
        gh,
        uv,
        uvx,
        git_bash,
        hf,
        hfd,
        hfd_script_without_bash,
        aria2c,
        modelscope,
        gh_auth,
        hf_auth,
    }
}

/// Checks `gh auth status` without reading or exposing any token.
#[must_use]
pub fn probe_gh_auth(gh: &ToolAvailability) -> CliAuthStatus {
    let ToolAvailability::Installed { location, .. } = gh else {
        return CliAuthStatus::Unavailable {
            reason: "未安装 gh CLI（gh 为 Go 原生程序，不支持 uvx 临时运行）".to_owned(),
        };
    };
    let mut cmd = Command::new(location);
    cmd.args(["auth", "status"]);
    hide_console_window(&mut cmd);
    let Ok(out) = cmd.output() else {
        return CliAuthStatus::NotAuthenticated { detail: None };
    };
    let text = combined_output_text(&out.stdout, &out.stderr);
    if out.status.success() {
        let summary = text
            .lines()
            .map(str::trim)
            .find(|l| {
                let low = l.to_ascii_lowercase();
                low.contains("logged in") || low.contains("account")
            })
            .unwrap_or("已登录 GitHub")
            .to_owned();
        CliAuthStatus::Authenticated { summary }
    } else {
        let detail = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(str::to_owned);
        CliAuthStatus::NotAuthenticated { detail }
    }
}

/// Checks `hf auth whoami` (natively or ephemerally via `uvx --from huggingface_hub hf`).
#[must_use]
pub fn probe_hf_auth(hf: &ToolAvailability) -> CliAuthStatus {
    let mut cmd = match hf {
        ToolAvailability::Installed { location, .. } => {
            let mut c = Command::new(location);
            c.args(["auth", "whoami"]);
            c
        }
        ToolAvailability::ViaUvx { uvx_path, .. } => {
            let mut c = Command::new(uvx_path);
            c.args(["--from", "huggingface_hub", "hf", "auth", "whoami"]);
            c
        }
        ToolAvailability::Missing => {
            return CliAuthStatus::Unavailable {
                reason: "未检测到 hf 与 uvx，无法检查 Hugging Face 登录状态".to_owned(),
            };
        }
    };
    hide_console_window(&mut cmd);
    let Ok(out) = cmd.output() else {
        return CliAuthStatus::NotAuthenticated { detail: None };
    };
    let text = combined_output_text(&out.stdout, &out.stderr);
    if out.status.success() {
        let low = text.to_ascii_lowercase();
        if low.contains("not logged in") {
            return CliAuthStatus::NotAuthenticated {
                detail: Some("Not logged in".to_owned()),
            };
        }
        let summary = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.to_ascii_lowercase().starts_with("orgs:"))
            .unwrap_or("已登录 Hugging Face")
            .to_owned();
        CliAuthStatus::Authenticated { summary }
    } else {
        let detail = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(str::to_owned);
        CliAuthStatus::NotAuthenticated { detail }
    }
}

/// Authenticates `gh` by streaming `token` strictly over `stdin` (`gh auth login --with-token`).
///
/// The token is never placed in argv, never persisted, never logged, and scrubbed from any
/// error message returned to the UI.
pub fn authenticate_gh_with_token(token: &str) -> Result<String, String> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Err("请输入 GitHub Token".to_owned());
    }
    let mut cmd = Command::new("gh");
    cmd.args(["auth", "login", "--with-token"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_console_window(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("无法启动 gh CLI: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{trimmed}");
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("gh auth login 执行失败: {e}"))?;
    if !out.status.success() {
        let msg = scrub_secret(&combined_output_text(&out.stdout, &out.stderr), trimmed);
        return Err(if msg.is_empty() {
            format!("gh 认证失败（退出码 {}）", out.status.code().unwrap_or(-1))
        } else {
            msg
        });
    }
    match probe_gh_auth(&ToolAvailability::Installed {
        location: "gh".to_owned(),
        detail: None,
    }) {
        CliAuthStatus::Authenticated { summary } => Ok(summary),
        _ => Ok("GitHub CLI 已完成认证".to_owned()),
    }
}

/// Authenticates Hugging Face CLI (`hf` or ephemeral `uvx --from huggingface_hub`) without
/// storing, logging, or exposing the raw token.
pub fn authenticate_hf_with_token(hf: &ToolAvailability, token: &str) -> Result<String, String> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Err("请输入 Hugging Face Token".to_owned());
    }
    let mut cmd = match hf {
        ToolAvailability::ViaUvx { uvx_path, .. } => {
            // Pass token via child environment only (never argv) into ephemeral huggingface_hub.
            let mut c = Command::new(uvx_path);
            c.args([
                "--from",
                "huggingface_hub",
                "python",
                "-c",
                "import os; from huggingface_hub import login; login(token=os.environ['HF_TOKEN'], add_to_git_credential=False)",
            ]);
            c.env("HF_TOKEN", trimmed);
            c
        }
        ToolAvailability::Installed { location, .. } => {
            let mut c = Command::new(location);
            c.args(["auth", "login", "--token", trimmed]);
            c
        }
        ToolAvailability::Missing => {
            return Err("未检测到 hf 与 uvx，请先安装 uv 或 hf CLI".to_owned());
        }
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_console_window(&mut cmd);
    let out = cmd
        .output()
        .map_err(|e| scrub_secret(&format!("无法启动 hf 认证命令: {e}"), trimmed))?;
    if !out.status.success() {
        let msg = scrub_secret(&combined_output_text(&out.stdout, &out.stderr), trimmed);
        return Err(if msg.is_empty() {
            format!("hf 认证失败（退出码 {}）", out.status.code().unwrap_or(-1))
        } else {
            msg
        });
    }
    match probe_hf_auth(hf) {
        CliAuthStatus::Authenticated { summary } => Ok(summary),
        _ => Ok("Hugging Face CLI 已完成认证".to_owned()),
    }
}

fn combined_output_text(stdout: &[u8], stderr: &[u8]) -> String {
    let out = String::from_utf8_lossy(stdout);
    let err = String::from_utf8_lossy(stderr);
    if out.trim().is_empty() {
        err.trim().to_owned()
    } else if err.trim().is_empty() {
        out.trim().to_owned()
    } else {
        format!("{}\n{}", out.trim(), err.trim())
    }
}

fn scrub_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        return text.to_owned();
    }
    text.replace(secret, "[REDACTED]")
}

/// Computes the recommended download runner for `source` and produces an explicit
/// `fallback_reason` whenever a preferred command (`aria2c`, `Git Bash`, `hfd.sh`, `hf`,
/// `modelscope`, `uvx`) is missing.
#[must_use]
pub fn plan_model_download(source: ModelDownloadSource, report: &ToolchainReport) -> DownloadPlan {
    match source {
        DownloadSourceKind::HfMirror => {
            if report.hfd.is_usable() && report.aria2c.is_usable() {
                return DownloadPlan {
                    runner: "hfd.sh + aria2c (Git Bash)".to_owned(),
                    fallback_reason: None,
                };
            }
            let missing_fast = if report.hfd_script_without_bash.is_some() {
                if report.aria2c.is_usable() {
                    "Git Bash（已屏蔽 WSL bash）"
                } else {
                    "Git Bash（已屏蔽 WSL bash）与 aria2c"
                }
            } else {
                match (report.hfd.is_usable(), report.aria2c.is_usable()) {
                    (false, false) => "hfd.sh / aria2c",
                    (true, false) => "aria2c",
                    (false, true) => "hfd.sh",
                    (true, true) => "",
                }
            };
            match &report.hf {
                ToolAvailability::Installed { .. } => DownloadPlan {
                    runner: "hf CLI (HF_ENDPOINT=hf-mirror.com)".to_owned(),
                    fallback_reason: Some(format!(
                        "未检测到 {missing_fast}，已回退至 hf CLI（单流）"
                    )),
                },
                ToolAvailability::ViaUvx { command, .. } => DownloadPlan {
                    runner: format!("{command} (临时 uvx)"),
                    fallback_reason: Some(format!(
                        "未检测到 {missing_fast} 与 hf 命令，已回退至临时命令 `{command}`"
                    )),
                },
                ToolAvailability::Missing => DownloadPlan {
                    runner: "内置 HTTP 断点续传下载器".to_owned(),
                    fallback_reason: Some(format!(
                        "未检测到 {missing_fast}、hf 与 uvx 命令，已回退至内置 HTTP 下载器"
                    )),
                },
            }
        }
        DownloadSourceKind::HuggingFace => match &report.hf {
            ToolAvailability::Installed { .. } => DownloadPlan {
                runner: "hf CLI (huggingface.co)".to_owned(),
                fallback_reason: None,
            },
            ToolAvailability::ViaUvx { command, .. } => DownloadPlan {
                runner: format!("{command} (临时 uvx)"),
                fallback_reason: Some(format!(
                    "未检测到 hf 命令，已改用临时命令 `{command}`（无需永久安装）"
                )),
            },
            ToolAvailability::Missing => DownloadPlan {
                runner: "内置 HTTP 断点续传下载器".to_owned(),
                fallback_reason: Some(
                    "未检测到 hf 与 uvx 命令，已回退至内置 HTTP 下载器".to_owned(),
                ),
            },
        },
        DownloadSourceKind::ModelScope => match &report.modelscope {
            ToolAvailability::Installed { .. } => DownloadPlan {
                runner: "modelscope CLI".to_owned(),
                fallback_reason: None,
            },
            ToolAvailability::ViaUvx { command, .. } => DownloadPlan {
                runner: format!("{command} (临时 uvx)"),
                fallback_reason: Some(format!(
                    "未检测到 modelscope 命令，已改用临时命令 `{command}`（无需永久安装）"
                )),
            },
            ToolAvailability::Missing => DownloadPlan {
                runner: "内置 HTTP 断点续传下载器".to_owned(),
                fallback_reason: Some(
                    "未检测到 modelscope 与 uvx 命令，已回退至内置 HTTP 下载器".to_owned(),
                ),
            },
        },
    }
}

/// Executes a model download by walking enabled sources in priority order (`ModelScope` ->
/// `HfMirror` -> `HuggingFace`), streaming CLI output and reporting explicit fallback reasons.
///
/// Returns `Err("FALLBACK_HTTP: ...")` if no CLI runner succeeded so callers downloading a single
/// file can transparently fall back to the built-in HTTP resumable downloader.
pub fn run_priority_cli_download(
    req: &CliDownloadRequest,
    report: &ToolchainReport,
    cancel: &Arc<AtomicBool>,
    on_log: &mut dyn FnMut(String),
) -> Result<CliDownloadResult, String> {
    let enabled: Vec<DownloadSourceKind> = req
        .sources
        .iter()
        .filter(|s| s.enabled)
        .map(|s| s.source)
        .collect();
    if enabled.is_empty() {
        return Err(
            "未启用任何下载源，请在「设置 → 镜像源与下载工具链」中至少开启一个。".to_owned(),
        );
    }

    fs::create_dir_all(&req.local_dir)
        .map_err(|e| format!("无法创建目标目录 {}: {e}", req.local_dir.display()))?;

    let mut errors = Vec::new();
    for source in enabled {
        if cancel.load(Ordering::Relaxed) {
            return Err("下载已取消".to_owned());
        }
        let plan = plan_model_download(source, report);
        let source_name = match source {
            DownloadSourceKind::ModelScope => "ModelScope",
            DownloadSourceKind::HfMirror => "hf-mirror.com",
            DownloadSourceKind::HuggingFace => "HuggingFace",
        };
        on_log(format!(
            "[download] 尝试源: {source_name} · 执行器: {}",
            plan.runner
        ));
        if let Some(reason) = &plan.fallback_reason {
            on_log(format!("[fallback] {reason}"));
        }

        let cmd_opt = build_cli_command_for_source(source, req, report);
        let Some((runner_label, cmd)) = cmd_opt else {
            let msg = format!("{source_name} 无可用 CLI 工具（{}）", plan.runner);
            on_log(format!("[fallback] {msg}"));
            errors.push(msg);
            continue;
        };

        match run_cancellable_command(cmd, cancel, on_log) {
            Ok(()) => {
                on_log(format!(
                    "[download] 完成：{source_name} ({runner_label}) -> {}",
                    req.local_dir.display()
                ));
                return Ok(CliDownloadResult {
                    source,
                    runner: runner_label,
                    local_dir: req.local_dir.clone(),
                });
            }
            Err(err) => {
                if cancel.load(Ordering::Relaxed) {
                    return Err("下载已取消".to_owned());
                }
                let hint = if source == DownloadSourceKind::ModelScope {
                    format!(
                        "{source_name} 失败（可能未收录该仓库或网络错误: {err}），切换下一优先级源"
                    )
                } else {
                    format!("{source_name} ({runner_label}) 失败: {err}，尝试下一优先级源")
                };
                on_log(format!("[fallback] {hint}"));
                errors.push(hint);
            }
        }
    }

    Err(format!("FALLBACK_HTTP: {}", errors.join(" | ")))
}

/// Prepared detached CLI download script and interpreter invocation.
#[derive(Clone, Debug)]
pub struct DetachedCliDownload {
    /// Human readable runner label(s) planned for the enabled CLI sources.
    pub runner_label: String,
    /// Wrapper script body to write to disk (LF line endings).
    pub script_body: String,
    /// Interpreter used to run the wrapper script (Git Bash).
    pub program: PathBuf,
    /// Arguments passed to the interpreter (the forward-slashed script path).
    pub args: Vec<std::ffi::OsString>,
}

/// Builds a detached multi-source CLI downloader wrapper when Git Bash and at least one CLI
/// runner are available.
///
/// The wrapper tries the enabled sources in priority order, logs each attempt, and writes the
/// final exit code atomically to `exit_path`. Returning `None` means the caller should keep
/// using the in-process `run_priority_cli_download` path (including its built-in HTTP fallback).
#[must_use]
pub fn prepare_detached_cli_download(
    req: &CliDownloadRequest,
    report: &ToolchainReport,
    script_path: &Path,
    exit_path: &Path,
) -> Option<DetachedCliDownload> {
    let ToolAvailability::Installed {
        location: bash_location,
        ..
    } = &report.git_bash
    else {
        return None;
    };

    let mut lines: Vec<String> = Vec::new();
    let mut runner_labels: Vec<String> = Vec::new();
    for pref in &req.sources {
        if !pref.enabled {
            continue;
        }
        let source = pref.source;
        let source_name = match source {
            DownloadSourceKind::ModelScope => "ModelScope",
            DownloadSourceKind::HfMirror => "hf-mirror.com",
            DownloadSourceKind::HuggingFace => "HuggingFace",
        };
        let plan = plan_model_download(source, report);
        let Some((runner_label, cmd)) = build_cli_command_for_source(source, req, report) else {
            lines.push(format!(
                "echo {}",
                bash_single_quote(&format!(
                    "[fallback] {source_name}: no usable CLI runner ({})",
                    plan.runner
                ))
            ));
            continue;
        };
        if !runner_labels.contains(&runner_label) {
            runner_labels.push(runner_label.clone());
        }
        lines.push(format!(
            "echo {}",
            bash_single_quote(&format!(
                "[download] source: {source_name} | runner: {runner_label}"
            ))
        ));
        if let Some(reason) = &plan.fallback_reason {
            lines.push(format!(
                "echo {}",
                bash_single_quote(&format!("[fallback] {reason}"))
            ));
        }
        lines.push(command_to_bash_line(&cmd));
        lines.push("rc=$?".to_owned());
        lines.push("if [ \"$rc\" -eq 0 ]; then".to_owned());
        lines.push(format!(
            "  echo {}",
            bash_single_quote(&format!(
                "[download] completed: {source_name} ({runner_label})"
            ))
        ));
        lines.push("  write_exit 0".to_owned());
        lines.push("  exit 0".to_owned());
        lines.push("fi".to_owned());
        lines.push(format!(
            "echo {} \"$rc\"",
            bash_single_quote(&format!(
                "[fallback] {source_name} ({runner_label}) failed with exit code"
            ))
        ));
        lines.push("LAST_RC=$rc".to_owned());
    }
    if runner_labels.is_empty() {
        return None;
    }

    let mut script = String::new();
    script.push_str("#!/usr/bin/env bash\n");
    script.push_str("# Generated by basalt-ui detached downloader; do not edit.\n");
    script.push_str("set +e\n");
    script.push_str("EXIT_FILE=");
    script.push_str(&bash_single_quote(&to_forward_slashes(exit_path)));
    script.push('\n');
    script.push_str("write_exit() {\n");
    script.push_str("  printf '%s\\n' \"$1\" > \"${EXIT_FILE}.tmp\" && mv -f \"${EXIT_FILE}.tmp\" \"$EXIT_FILE\"\n");
    script.push_str("}\n");
    script.push_str("LAST_RC=1\n");
    for line in lines {
        script.push_str(&line);
        script.push('\n');
    }
    script.push_str("echo \"[download] all configured CLI sources failed (last exit $LAST_RC)\"\n");
    script.push_str("write_exit \"$LAST_RC\"\n");
    script.push_str("exit \"$LAST_RC\"\n");

    Some(DetachedCliDownload {
        runner_label: runner_labels.join(" -> "),
        script_body: script,
        program: PathBuf::from(bash_location),
        args: vec![std::ffi::OsString::from(to_forward_slashes(script_path))],
    })
}

fn bash_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn to_forward_slashes_text(value: &str) -> String {
    value.replace('\\', "/")
}

fn command_to_bash_line(cmd: &Command) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (key, value) in cmd.get_envs() {
        let Some(value) = value else {
            continue;
        };
        let key_text = key.to_string_lossy();
        let value_text = to_forward_slashes_text(&value.to_string_lossy());
        parts.push(format!("{key_text}={}", bash_single_quote(&value_text)));
    }
    let program = to_forward_slashes_text(&cmd.get_program().to_string_lossy());
    parts.push(bash_single_quote(&program));
    for arg in cmd.get_args() {
        let arg_text = to_forward_slashes_text(&arg.to_string_lossy());
        parts.push(bash_single_quote(&arg_text));
    }
    parts.join(" ")
}

fn build_cli_command_for_source(
    source: DownloadSourceKind,
    req: &CliDownloadRequest,
    report: &ToolchainReport,
) -> Option<(String, Command)> {
    let local_dir_str = req.local_dir.to_string_lossy().into_owned();
    let endpoint = match source {
        DownloadSourceKind::HfMirror => "https://hf-mirror.com",
        DownloadSourceKind::HuggingFace => "https://huggingface.co",
        DownloadSourceKind::ModelScope => "",
    };

    match req.preferred_downloader {
        PreferredDownloader::HfdAria2c if source != DownloadSourceKind::ModelScope => {
            if let Some(cmd) = build_hfd_command(req, report, endpoint) {
                return Some(("hfd.sh + aria2c".to_owned(), cmd));
            }
            return build_hf_cli_command(req, report, endpoint);
        }
        PreferredDownloader::HfCli if source != DownloadSourceKind::ModelScope => {
            return build_hf_cli_command(req, report, endpoint);
        }
        PreferredDownloader::ModelScopeCli if source == DownloadSourceKind::ModelScope => {}
        _ => {}
    }

    match source {
        DownloadSourceKind::ModelScope => match &report.modelscope {
            ToolAvailability::Installed { location, .. } => {
                let mut cmd = Command::new(location);
                cmd.args(["download", "--model", &req.repo_id]);
                if !req.include_files.is_empty() {
                    cmd.arg("--include");
                    cmd.args(&req.include_files);
                }
                cmd.args(["--local_dir", &local_dir_str]);
                hide_console_window(&mut cmd);
                Some(("modelscope CLI".to_owned(), cmd))
            }
            ToolAvailability::ViaUvx { uvx_path, .. } => {
                let mut cmd = Command::new(uvx_path);
                cmd.args(["modelscope", "download", "--model", &req.repo_id]);
                if !req.include_files.is_empty() {
                    cmd.arg("--include");
                    cmd.args(&req.include_files);
                }
                cmd.args(["--local_dir", &local_dir_str]);
                hide_console_window(&mut cmd);
                Some(("uvx modelscope".to_owned(), cmd))
            }
            ToolAvailability::Missing => None,
        },
        DownloadSourceKind::HfMirror => {
            if report.hfd.is_usable()
                && report.aria2c.is_usable()
                && let Some(cmd) = build_hfd_command(req, report, "https://hf-mirror.com")
            {
                return Some(("hfd.sh + aria2c".to_owned(), cmd));
            }
            build_hf_cli_command(req, report, "https://hf-mirror.com")
        }
        DownloadSourceKind::HuggingFace => {
            build_hf_cli_command(req, report, "https://huggingface.co")
        }
    }
}

fn build_hfd_command(
    req: &CliDownloadRequest,
    report: &ToolchainReport,
    endpoint: &str,
) -> Option<Command> {
    let ToolAvailability::Installed { location, .. } = &report.hfd else {
        return None;
    };
    let forward_dir = to_forward_slashes(&req.local_dir);
    let mut args = vec![
        req.repo_id.clone(),
        "--tool".to_owned(),
        "aria2c".to_owned(),
        "-x".to_owned(),
        "8".to_owned(),
        "-j".to_owned(),
        "4".to_owned(),
        "--local-dir".to_owned(),
        forward_dir,
    ];
    if !req.include_files.is_empty() {
        args.push("--include".to_owned());
        args.extend(req.include_files.iter().cloned());
    }

    let is_sh = location.to_ascii_lowercase().ends_with(".sh");
    let mut cmd = if is_sh {
        let ToolAvailability::Installed {
            location: bash_path,
            ..
        } = &report.git_bash
        else {
            return None;
        };
        let mut c = Command::new(bash_path);
        c.arg(to_forward_slashes(Path::new(location)));
        c.args(&args);
        c
    } else {
        let mut c = Command::new(location);
        c.args(&args);
        c
    };
    cmd.env("HF_ENDPOINT", endpoint);
    hide_console_window(&mut cmd);
    Some(cmd)
}

fn build_hf_cli_command(
    req: &CliDownloadRequest,
    report: &ToolchainReport,
    endpoint: &str,
) -> Option<(String, Command)> {
    let local_dir_str = req.local_dir.to_string_lossy().into_owned();
    match &report.hf {
        ToolAvailability::Installed { location, .. } => {
            let mut cmd = Command::new(location);
            cmd.arg("download").arg(&req.repo_id);
            if !req.include_files.is_empty() {
                cmd.args(&req.include_files);
            }
            cmd.args(["--local-dir", &local_dir_str]);
            cmd.env("HF_ENDPOINT", endpoint);
            hide_console_window(&mut cmd);
            Some(("hf CLI".to_owned(), cmd))
        }
        ToolAvailability::ViaUvx { uvx_path, .. } => {
            let mut cmd = Command::new(uvx_path);
            cmd.args(["--from", "huggingface_hub", "hf", "download", &req.repo_id]);
            if !req.include_files.is_empty() {
                cmd.args(&req.include_files);
            }
            cmd.args(["--local-dir", &local_dir_str]);
            cmd.env("HF_ENDPOINT", endpoint);
            hide_console_window(&mut cmd);
            Some(("uvx hf".to_owned(), cmd))
        }
        ToolAvailability::Missing => None,
    }
}

fn run_cancellable_command(
    mut cmd: Command,
    cancel: &Arc<AtomicBool>,
    on_log: &mut dyn FnMut(String),
) -> Result<(), String> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to launch command: {e}"))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (tx, rx) = std::sync::mpsc::channel::<String>();

    let t1 = stdout.map(|out| {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    let _ = tx.send(trimmed.to_owned());
                }
            }
        })
    });
    let t2 = stderr.map(|err| {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    let _ = tx.send(trimmed.to_owned());
                }
            }
        })
    });
    drop(tx);

    loop {
        while let Ok(line) = rx.try_recv() {
            on_log(line);
        }
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(h) = t1 {
                let _ = h.join();
            }
            if let Some(h) = t2 {
                let _ = h.join();
            }
            return Err("cancelled".to_owned());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if let Some(h) = t1 {
                    let _ = h.join();
                }
                if let Some(h) = t2 {
                    let _ = h.join();
                }
                while let Ok(line) = rx.try_recv() {
                    on_log(line);
                }
                return if status.success() {
                    Ok(())
                } else {
                    Err(format!("exit code {}", status.code().unwrap_or(-1)))
                };
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(80)),
            Err(e) => return Err(format!("wait failed: {e}")),
        }
    }
}

/// Downloads the lightweight official `hfd.sh` script from `hf-mirror.com` into `dest`.
pub fn install_hfd_script(dest: &Path) -> Result<PathBuf, String> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("failed to create tools dir: {e}"))?;
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio runtime failed: {e}"))?;
    let body = rt.block_on(async {
        let client = reqwest::Client::builder()
            .user_agent("basalt-ui/0.1")
            .build()
            .map_err(|e| format!("http client failed: {e}"))?;
        let resp = client
            .get(HFD_SCRIPT_URL)
            .send()
            .await
            .map_err(|e| format!("GET {HFD_SCRIPT_URL} failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("hfd.sh download returned HTTP {}", resp.status()));
        }
        resp.text()
            .await
            .map_err(|e| format!("failed to read hfd.sh body: {e}"))
    })?;
    if !body.contains("hfd") && !body.contains("hf-mirror") {
        return Err("downloaded hfd.sh did not look like a valid hfd script".to_owned());
    }
    fs::write(dest, body).map_err(|e| format!("failed to write {}: {e}", dest.display()))?;
    Ok(dest.to_path_buf())
}

/// Returns `true` if `path` points to a Windows WSL `bash.exe` stub, which must be blacklisted.
#[must_use]
pub fn is_wsl_bash_path(path: &Path) -> bool {
    let lower = path
        .to_string_lossy()
        .to_ascii_lowercase()
        .replace('/', "\\");
    lower.contains("\\windows\\system32\\bash.exe")
        || lower.contains("\\windows\\syswow64\\bash.exe")
        || lower.contains("\\microsoft\\windowsapps\\bash.exe")
}

/// Derives candidate Git Bash paths (`bin/bash.exe`, `usr/bin/bash.exe`) from a `git.exe` path.
#[must_use]
pub fn git_bash_candidates_from_git_exe(git_exe: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Some(parent) = git_exe.parent() else {
        return out;
    };
    // Direct sibling (e.g. `.../Git/bin/git.exe` -> `.../Git/bin/bash.exe`)
    out.push(parent.join("bash.exe"));
    if let Some(root) = parent.parent() {
        out.push(root.join("bin").join("bash.exe"));
        out.push(root.join("usr").join("bin").join("bash.exe"));
        // Handle `.../mingw64/bin/git.exe` -> `.../usr/bin/bash.exe` & `.../bin/bash.exe`
        if let Some(grand) = root.parent() {
            out.push(grand.join("bin").join("bash.exe"));
            out.push(grand.join("usr").join("bin").join("bash.exe"));
        }
    }
    out
}

/// Finds a non-WSL Bash executable. On Windows, prioritizes the user's installed Git directory
/// first, then non-WSL `PATH` entries, then common Git for Windows install folders.
fn probe_non_wsl_bash() -> ToolAvailability {
    #[cfg(windows)]
    {
        let mut candidates: Vec<PathBuf> = Vec::new();

        // 1. Derive Git Bash directly from installed `git.exe` on PATH.
        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let git_exe = dir.join("git.exe");
                if git_exe.is_file() {
                    candidates.extend(git_bash_candidates_from_git_exe(&git_exe));
                }
            }
            // 2. Scan PATH for any non-WSL bash.exe.
            for dir in std::env::split_paths(&path_var) {
                let bash_exe = dir.join("bash.exe");
                if bash_exe.is_file() && !is_wsl_bash_path(&bash_exe) {
                    candidates.push(bash_exe);
                }
            }
        }

        // 3. Common Git for Windows / Scoop locations.
        if let Ok(profile) = std::env::var("USERPROFILE") {
            candidates.push(
                PathBuf::from(&profile)
                    .join("scoop")
                    .join("apps")
                    .join("git")
                    .join("current")
                    .join("bin")
                    .join("bash.exe"),
            );
        }
        if let Ok(pf) = std::env::var("ProgramFiles") {
            candidates.push(PathBuf::from(pf).join("Git").join("bin").join("bash.exe"));
        }
        if let Ok(pf86) = std::env::var("ProgramFiles(x86)") {
            candidates.push(PathBuf::from(pf86).join("Git").join("bin").join("bash.exe"));
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            candidates.push(
                PathBuf::from(local)
                    .join("Programs")
                    .join("Git")
                    .join("bin")
                    .join("bash.exe"),
            );
        }

        for cand in candidates {
            if !cand.is_file() || is_wsl_bash_path(&cand) {
                continue;
            }
            if let Some(ver) = probe_path_version_line(&cand, &["--version"]) {
                return ToolAvailability::Installed {
                    location: cand.to_string_lossy().into_owned(),
                    detail: Some(ver),
                };
            }
        }
        ToolAvailability::Missing
    }
    #[cfg(not(windows))]
    {
        if let Some(bash) = find_executable_in_path("bash") {
            let ver = probe_path_version_line(&bash, &["--version"]);
            return ToolAvailability::Installed {
                location: bash.to_string_lossy().into_owned(),
                detail: ver,
            };
        }
        ToolAvailability::Missing
    }
}

fn probe_uvx(uv: &ToolAvailability) -> ToolAvailability {
    if let ToolAvailability::Installed { location, .. } = uv {
        let uv_path = PathBuf::from(location);
        let sibling_name = if cfg!(windows) { "uvx.exe" } else { "uvx" };
        if let Some(sibling) = uv_path.parent().map(|d| d.join(sibling_name))
            && sibling.is_file()
        {
            let detail = probe_path_version_line(&sibling, &["--version"]);
            return ToolAvailability::Installed {
                location: sibling.to_string_lossy().into_owned(),
                detail,
            };
        }
    }
    probe_command_version("uvx", &["--version"])
}

/// Discovers `hfd` on `PATH` (any `hfd` / `hfd.exe` / `hfd.cmd` / `hfd.bat` / `hfd.sh`) or
/// `bundled_hfd_path`, verifying purely by running `--help` and checking the help signature.
fn probe_hfd(
    bundled_hfd_path: Option<&Path>,
    git_bash: &ToolAvailability,
) -> (ToolAvailability, Option<PathBuf>) {
    let mut native_candidates: Vec<PathBuf> = Vec::new();
    let mut script_candidates: Vec<PathBuf> = Vec::new();

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let stem_ok = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s.eq_ignore_ascii_case("hfd"));
                if !stem_ok {
                    continue;
                }
                let is_sh = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("sh"));
                if is_sh {
                    script_candidates.push(path);
                } else {
                    native_candidates.push(path);
                }
            }
        }
    }

    for found in native_candidates {
        if let Some(help) = probe_native_hfd_help(&found) {
            return (
                ToolAvailability::Installed {
                    location: found.to_string_lossy().into_owned(),
                    detail: Some(help),
                },
                None,
            );
        }
    }

    if let Some(bundled) = bundled_hfd_path
        && bundled.is_file()
    {
        script_candidates.push(bundled.to_path_buf());
    }

    let bash_path = match git_bash {
        ToolAvailability::Installed { location, .. } => Some(PathBuf::from(location)),
        _ => None,
    };

    for script in &script_candidates {
        if let Some(bash) = &bash_path {
            if let Some(help) = probe_sh_hfd_help(bash, script) {
                return (
                    ToolAvailability::Installed {
                        location: script.to_string_lossy().into_owned(),
                        detail: Some(format!("{} · {help}", script.display())),
                    },
                    None,
                );
            }
        } else {
            return (ToolAvailability::Missing, Some(script.clone()));
        }
    }

    (ToolAvailability::Missing, None)
}

fn probe_command_version(program: &str, args: &[&str]) -> ToolAvailability {
    let mut cmd = Command::new(program);
    cmd.args(args);
    hide_console_window(&mut cmd);
    let Ok(output) = cmd.output() else {
        return ToolAvailability::Missing;
    };
    if !output.status.success() {
        return ToolAvailability::Missing;
    }
    let detail = extract_clean_version_line(&output.stdout)
        .or_else(|| extract_clean_version_line(&output.stderr));
    ToolAvailability::Installed {
        location: program.to_owned(),
        detail,
    }
}

fn probe_native_hfd_help(program: &Path) -> Option<String> {
    let mut cmd = Command::new(program);
    cmd.arg("--help");
    hide_console_window(&mut cmd);
    let output = cmd.output().ok()?;
    verify_hfd_help_output(&output.stdout, &output.stderr)
}

fn probe_sh_hfd_help(bash: &Path, script: &Path) -> Option<String> {
    let mut cmd = Command::new(bash);
    cmd.arg(to_forward_slashes(script)).arg("--help");
    hide_console_window(&mut cmd);
    let output = cmd.output().ok()?;
    verify_hfd_help_output(&output.stdout, &output.stderr)
}

fn verify_hfd_help_output(stdout: &[u8], stderr: &[u8]) -> Option<String> {
    let combined_out = String::from_utf8_lossy(stdout);
    let combined_err = String::from_utf8_lossy(stderr);
    let text = if combined_out.trim().is_empty() {
        combined_err
    } else {
        combined_out
    };
    let lower = text.to_ascii_lowercase();
    if lower.contains("--local-dir")
        || lower.contains("repo_id")
        || lower.contains("hfd")
        || lower.contains("hugging")
    {
        text.lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.eq_ignore_ascii_case("usage:"))
            .or_else(|| text.lines().map(str::trim).find(|l| !l.is_empty()))
            .map(str::to_owned)
    } else {
        None
    }
}

fn probe_path_version_line(path: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new(path);
    cmd.args(args);
    hide_console_window(&mut cmd);
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    extract_clean_version_line(&output.stdout)
        .or_else(|| extract_clean_version_line(&output.stderr))
}

/// Extracts a clean human-readable version line from CLI output, skipping ASCII art banners
/// (such as `modelscope --version`'s 10-line ASCII banner above `ModelScope CLI 1.37.1`).
#[must_use]
pub fn extract_clean_version_line(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let mut fallback: Option<String> = None;

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || is_ascii_art_banner(line) {
            continue;
        }
        // Prefer a line containing a version number like `1.37.1` or `0.8.0`.
        if contains_semver_digits(line) {
            return Some(line.to_owned());
        }
        if fallback.is_none() {
            fallback = Some(line.to_owned());
        }
    }
    fallback
}

fn is_ascii_art_banner(line: &str) -> bool {
    let non_ws: Vec<char> = line.chars().filter(|c| !c.is_whitespace()).collect();
    if non_ws.is_empty() {
        return true;
    }
    let punct = non_ws.iter().filter(|&&c| !c.is_alphanumeric()).count();
    // ASCII banners consist mostly of `_`, `-`, `(`, `)`, `/`, `\`, `|`, `'`, `.`, `` ` ``.
    punct * 2 > non_ws.len()
}

fn contains_semver_digits(line: &str) -> bool {
    let bytes = line.as_bytes();
    for i in 1..bytes.len().saturating_sub(1) {
        if bytes[i] == b'.' && bytes[i - 1].is_ascii_digit() && bytes[i + 1].is_ascii_digit() {
            return true;
        }
    }
    false
}

fn to_forward_slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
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

    fn empty_report() -> ToolchainReport {
        ToolchainReport {
            gh: ToolAvailability::Missing,
            uv: ToolAvailability::Missing,
            uvx: ToolAvailability::Missing,
            git_bash: ToolAvailability::Missing,
            hf: ToolAvailability::Missing,
            hfd: ToolAvailability::Missing,
            hfd_script_without_bash: None,
            aria2c: ToolAvailability::Missing,
            modelscope: ToolAvailability::Missing,
            gh_auth: CliAuthStatus::Unavailable {
                reason: "missing".to_owned(),
            },
            hf_auth: CliAuthStatus::Unavailable {
                reason: "missing".to_owned(),
            },
        }
    }

    #[test]
    fn hf_mirror_plan_reports_explicit_missing_aria2c_and_uses_uvx_fallback() {
        let mut report = empty_report();
        report.hfd = ToolAvailability::Installed {
            location: "data/tools/hfd.sh".to_owned(),
            detail: None,
        };
        report.hf = ToolAvailability::ViaUvx {
            uvx_path: "uvx.exe".to_owned(),
            command: "uvx --from huggingface_hub hf".to_owned(),
        };

        let plan = plan_model_download(ModelDownloadSource::HfMirror, &report);
        assert!(plan.runner.contains("uvx"));
        let reason = plan.fallback_reason.expect("explicit fallback reason");
        assert!(reason.contains("aria2c"));
    }

    #[test]
    fn modelscope_plan_prefers_ephemeral_uvx_when_cli_missing() {
        let mut report = empty_report();
        report.modelscope = ToolAvailability::ViaUvx {
            uvx_path: "uvx.exe".to_owned(),
            command: "uvx modelscope".to_owned(),
        };
        let plan = plan_model_download(ModelDownloadSource::ModelScope, &report);
        assert!(plan.runner.contains("uvx modelscope"));
        assert!(
            plan.fallback_reason
                .as_deref()
                .is_some_and(|r| r.contains("modelscope"))
        );
    }

    #[test]
    fn skips_modelscope_ascii_banner_and_extracts_clean_version() {
        let raw = br"
 _   .-')                _ .-') _     ('-.             .-')
( '.( OO )_             ( (  OO) )  _(  OO)           ( OO ).
 `--'   `--'     `-----' `-------'  `------'`------'  `-----'

ModelScope CLI 1.37.1
";
        assert_eq!(
            extract_clean_version_line(raw).as_deref(),
            Some("ModelScope CLI 1.37.1")
        );
    }

    #[test]
    fn blacklists_wsl_bash_paths_and_derives_git_bash_from_git_exe() {
        assert!(is_wsl_bash_path(Path::new(r"C:\Windows\System32\bash.exe")));
        assert!(is_wsl_bash_path(Path::new(
            r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\bash.exe"
        )));
        assert!(!is_wsl_bash_path(Path::new(
            r"C:\Users\me\scoop\apps\git\current\bin\bash.exe"
        )));

        let cands =
            git_bash_candidates_from_git_exe(Path::new(r"C:\Program Files\Git\cmd\git.exe"));
        assert!(
            cands
                .iter()
                .any(|p| p.ends_with(Path::new("Git/bin/bash.exe"))
                    || p.ends_with(Path::new(r"Git\bin\bash.exe")))
        );
    }

    #[test]
    fn detached_script_runs_sources_in_priority_order_and_writes_exit_code() {
        let mut report = empty_report();
        report.git_bash = ToolAvailability::Installed {
            location: r"C:\Program Files\Git\bin\bash.exe".to_owned(),
            detail: None,
        };
        report.aria2c = ToolAvailability::Installed {
            location: "aria2c".to_owned(),
            detail: None,
        };
        report.hfd = ToolAvailability::Installed {
            location: r"D:\tools\my-bin\hfd.sh".to_owned(),
            detail: None,
        };
        let req = CliDownloadRequest {
            repo_id: "nokeepai/model".to_owned(),
            include_files: vec!["a b'c.basalt".to_owned()],
            local_dir: PathBuf::from(r"D:\my models\owner-repo"),
            sources: vec![
                DownloadSourcePref {
                    source: DownloadSourceKind::ModelScope,
                    enabled: true,
                },
                DownloadSourcePref {
                    source: DownloadSourceKind::HfMirror,
                    enabled: true,
                },
            ],
            preferred_downloader: PreferredDownloader::Auto,
        };
        let script_path = Path::new(r"D:\my models\owner-repo\.basalt-download\download.sh");
        let exit_path = Path::new(r"D:\my models\owner-repo\.basalt-download\download.exit");
        let prepared = prepare_detached_cli_download(&req, &report, script_path, exit_path)
            .expect("detached plan with Git Bash and hfd");
        assert_eq!(prepared.runner_label, "hfd.sh + aria2c");
        assert_eq!(
            prepared.program,
            PathBuf::from(r"C:\Program Files\Git\bin\bash.exe")
        );
        assert_eq!(
            prepared.args,
            vec![std::ffi::OsString::from(
                "D:/my models/owner-repo/.basalt-download/download.sh"
            )]
        );
        let script = &prepared.script_body;
        assert!(script.starts_with("#!/usr/bin/env bash\n"));
        assert!(
            script.contains("EXIT_FILE='D:/my models/owner-repo/.basalt-download/download.exit'")
        );
        assert!(script.contains("write_exit 0"));
        assert!(script.contains("[download] source: hf-mirror.com | runner: hfd.sh + aria2c"));
        // The hfd command runs through the discovered Git Bash, with quoted/escaped args.
        assert!(script.contains("'C:/Program Files/Git/bin/bash.exe'"));
        assert!(script.contains("'D:/tools/my-bin/hfd.sh'"));
        assert!(script.contains("'--include' 'a b'\\''c.basalt'"));
        assert!(script.contains("HF_ENDPOINT='https://hf-mirror.com'"));
        // ModelScope has no CLI runner, so it is skipped before the mirror attempt.
        let ms_pos = script
            .find("[fallback] ModelScope: no usable CLI runner")
            .expect("ms skip");
        let mirror_pos = script
            .find("[download] source: hf-mirror.com")
            .expect("mirror");
        assert!(ms_pos < mirror_pos);
        // Atomic exit marker write and non-zero fallthrough both exist.
        assert!(script.contains("mv -f \"${EXIT_FILE}.tmp\" \"$EXIT_FILE\""));
        assert!(script.contains("write_exit \"$LAST_RC\""));
    }

    #[test]
    fn detached_plan_requires_git_bash_and_a_cli_runner() {
        let mut report = empty_report();
        let req = CliDownloadRequest {
            repo_id: "owner/repo".to_owned(),
            include_files: Vec::new(),
            local_dir: PathBuf::from("D:/models/owner-repo"),
            sources: vec![DownloadSourcePref {
                source: DownloadSourceKind::HfMirror,
                enabled: true,
            }],
            preferred_downloader: PreferredDownloader::Auto,
        };
        report.hfd = ToolAvailability::Installed {
            location: "data/tools/hfd.sh".to_owned(),
            detail: None,
        };
        report.aria2c = ToolAvailability::Installed {
            location: "aria2c".to_owned(),
            detail: None,
        };
        // No Git Bash: caller must keep using the in-process runner.
        assert!(
            prepare_detached_cli_download(
                &req,
                &report,
                Path::new("D:/models/x/download.sh"),
                Path::new("D:/models/x/download.exit"),
            )
            .is_none()
        );
        // Git Bash present but no CLI for any enabled source: fall back to in-process/HTTP.
        report.git_bash = ToolAvailability::Installed {
            location: "bash.exe".to_owned(),
            detail: None,
        };
        report.hfd = ToolAvailability::Missing;
        assert!(
            prepare_detached_cli_download(
                &req,
                &report,
                Path::new("D:/models/x/download.sh"),
                Path::new("D:/models/x/download.exit"),
            )
            .is_none()
        );
    }

    #[test]
    fn detached_script_executes_with_fake_cli_when_git_bash_is_available() {
        let ToolAvailability::Installed { location, .. } = probe_non_wsl_bash() else {
            return;
        };
        let temp = tempfile::TempDir::new().expect("tempdir");
        let root = to_forward_slashes(temp.path());
        let args_file = format!("{root}/args.txt");
        let fake_cli = temp.path().join("fake_hf.sh");
        let fake_script = format!(
            "#!/usr/bin/env bash\nprintf '%s\\n' \"$@\" > '{}'\nexit 0\n",
            args_file
        );
        std::fs::write(&fake_cli, fake_script.as_bytes()).expect("write fake cli");

        let mut report = empty_report();
        report.git_bash = ToolAvailability::Installed {
            location,
            detail: None,
        };
        report.hf = ToolAvailability::Installed {
            location: to_forward_slashes(&fake_cli),
            detail: None,
        };
        let local_dir = temp.path().join("model-dir");
        let script_path = temp.path().join("download.sh");
        let exit_path = temp.path().join("download.exit");
        let req = CliDownloadRequest {
            repo_id: "owner/repo".to_owned(),
            include_files: vec!["model.basalt".to_owned()],
            local_dir,
            sources: vec![DownloadSourcePref {
                source: DownloadSourceKind::HfMirror,
                enabled: true,
            }],
            preferred_downloader: PreferredDownloader::HfCli,
        };
        let prepared = prepare_detached_cli_download(&req, &report, &script_path, &exit_path)
            .expect("detached plan with real Git Bash");
        std::fs::write(&script_path, prepared.script_body.as_bytes()).expect("write wrapper");
        let output = std::process::Command::new(&prepared.program)
            .args(&prepared.args)
            .output()
            .expect("run wrapper with Git Bash");
        assert!(
            output.status.success(),
            "wrapper failed: status={:?} stdout={} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(read_file_trimmed(&exit_path), Some("0".to_owned()));
        let args = read_file_trimmed(Path::new(&args_file)).expect("fake cli args");
        assert!(args.contains("download\nowner/repo\n"), "args: {args}");
        assert!(args.contains("model.basalt"), "args: {args}");
    }

    fn read_file_trimmed(path: &Path) -> Option<String> {
        std::fs::read_to_string(path)
            .ok()
            .map(|s| s.trim().to_owned())
    }
}
