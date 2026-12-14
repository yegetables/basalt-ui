//! Helpers for detached CLI download runs.
//!
//! Detached runs (hfd + aria2c, hf CLI, ModelScope CLI) execute in their own process tree and
//! report through files in `<local_dir>/.basalt-download/`:
//!
//! - `download.sh`: generated wrapper that tries sources in priority order and writes the exit code
//! - `download.log`: combined stdout/stderr redirected by the detached spawn
//! - `download.exit`: atomic exit-code marker written when the wrapper ends
//!
//! Keeping this bookkeeping in `basalt-hub` (UI-free) lets the app reconcile a restarted UI with
//! a still-running or already-finished downloader using pure, unit-tested rules.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::manager::{DownloadTask, DownloaderKind, TaskStatus, detect_external_files_ready};

/// Subdirectory inside `local_dir` holding detached-run control files.
pub const RUN_DIR_NAME: &str = ".basalt-download";
/// Log file name inside the run directory.
pub const RUN_LOG_NAME: &str = "download.log";
/// Exit-code file name inside the run directory.
pub const RUN_EXIT_NAME: &str = "download.exit";
/// Wrapper script name inside the run directory.
pub const RUN_SCRIPT_NAME: &str = "download.sh";
/// Temporary file used before atomically renaming the exit marker into place.
pub const RUN_EXIT_TMP_NAME: &str = "download.exit.tmp";

/// Returns `<local_dir>/.basalt-download`.
#[must_use]
pub fn run_dir(local_dir: &Path) -> PathBuf {
    local_dir.join(RUN_DIR_NAME)
}

/// Returns `<local_dir>/.basalt-download/download.log`.
#[must_use]
pub fn run_log_path(local_dir: &Path) -> PathBuf {
    run_dir(local_dir).join(RUN_LOG_NAME)
}

/// Returns `<local_dir>/.basalt-download/download.exit`.
#[must_use]
pub fn run_exit_path(local_dir: &Path) -> PathBuf {
    run_dir(local_dir).join(RUN_EXIT_NAME)
}

/// Returns `<local_dir>/.basalt-download/download.sh`.
#[must_use]
pub fn run_script_path(local_dir: &Path) -> PathBuf {
    run_dir(local_dir).join(RUN_SCRIPT_NAME)
}

/// Builds a unique session-local Windows Job Object name for a detached run.
///
/// Each launch gets its own name so a resume never collides with a previous terminated job;
/// the name is persisted in [`crate::manager::DetachedRun`] so a restarted UI can kill the
/// entire process tree later.
#[must_use]
pub fn run_job_name(task_id: &str, stamp_ms: u64) -> String {
    let safe: String = task_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    format!("Local\\BasaltUI-Download-{safe}-{stamp_ms}")
}

/// Removes the wrapper script and exit marker after a completed task. The log is kept for
/// diagnostics until the task record/directory is removed.
pub fn cleanup_run_artifacts(local_dir: &Path) {
    let dir = run_dir(local_dir);
    for name in [RUN_SCRIPT_NAME, RUN_EXIT_NAME, RUN_EXIT_TMP_NAME] {
        let path = dir.join(name);
        if path.is_file() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Reads a wrapper exit code; a truncated or absent file yields `None`.
#[must_use]
pub fn read_exit_code(exit_path: &Path) -> Option<i32> {
    fs::read_to_string(exit_path)
        .ok()?
        .trim()
        .parse::<i32>()
        .ok()
}

/// Evidence observed for one detached task during reconciliation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunEvidence {
    /// Process identity (PID + creation time) still matches a live process.
    pub process_alive: bool,
    /// Exit code written by the wrapper, if the run already ended.
    pub exit_code: Option<i32>,
    /// Expected artifacts exist with final size and no `.aria2`/`.part` companions.
    pub artifacts_ready: bool,
}

/// Action chosen by [`decide_run`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunDecision {
    /// Process is still alive: keep showing the task as downloading and tail its log.
    Adopted,
    /// Download finished: start SHA-256 verification (the digest is the final authority).
    Verify,
    /// Process ended without a complete artifact set: pause and keep partial files for resume.
    Paused {
        /// Exit code written by the wrapper, when it got far enough to write one.
        exit_code: Option<i32>,
    },
}

/// Pure reconciliation rule for a detached download run.
#[must_use]
pub fn decide_run(evidence: RunEvidence) -> RunDecision {
    if evidence.process_alive {
        return RunDecision::Adopted;
    }
    if evidence.exit_code == Some(0) || evidence.artifacts_ready {
        return RunDecision::Verify;
    }
    RunDecision::Paused {
        exit_code: evidence.exit_code,
    }
}

/// Reconciles a task that owns a detached run against process/exit/artifact evidence.
///
/// Returns `None` when the task has no detached run record.
#[must_use]
pub fn reconcile_task(task: &DownloadTask, process_alive: bool) -> Option<RunDecision> {
    let run = task.run.as_ref()?;
    Some(decide_run(RunEvidence {
        process_alive,
        exit_code: read_exit_code(&run.exit_file),
        artifacts_ready: detect_external_files_ready(task),
    }))
}

/// Returns `true` when a dead detached run should automatically switch to built-in HTTP.
///
/// Only single-file tasks can use the built-in HTTP downloader, and only an implicitly failed
/// run (still marked `Downloading`, wrapper exited non-zero or died without a marker) qualifies;
/// explicit user pause/cancel transitions happen before polling and are not eligible.
#[must_use]
pub fn should_fallback_to_http(task: &DownloadTask, decision: RunDecision) -> bool {
    task.files.len() == 1
        && task.status == TaskStatus::Downloading
        && matches!(decision, RunDecision::Paused { exit_code } if exit_code != Some(0))
}

/// Marks a single-file task as a built-in HTTP fallback transfer.
///
/// Clears the detached run and persists `BuiltinHttp` as the task downloader so a later restart
/// keeps the fallback choice and manual resume continues from the HTTP `.part` checkpoint.
/// Returns `false` when the task does not describe exactly one expected file.
pub fn apply_http_fallback_state(task: &mut DownloadTask) -> bool {
    if task.files.len() != 1 {
        return false;
    }
    task.run = None;
    task.downloader = DownloaderKind::BuiltinHttp;
    task.status = TaskStatus::Downloading;
    task.error = None;
    true
}

/// Summary of startup normalization for persisted download tasks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LoadNormalizationSummary {
    /// Detached runs left `Downloading` so the poll loop can adopt or reconcile them.
    pub detached_resumed: usize,
    /// In-process transfers that cannot survive app exit and became `Paused`.
    pub in_process_paused: usize,
}

/// Applies restart recovery rules to persisted tasks.
///
/// Detached runs keep `Downloading` (the poll loop reconciles process evidence), while in-process
/// transfers (built-in HTTP or legacy CLI) become `Paused` so the user can resume from `.part`.
pub fn normalize_loaded_tasks(tasks: &mut [DownloadTask]) -> LoadNormalizationSummary {
    let mut summary = LoadNormalizationSummary::default();
    for task in tasks {
        if matches!(task.status, TaskStatus::Downloading | TaskStatus::Verifying) {
            let before = task.status;
            let has_run = task.run.is_some();
            if has_run {
                task.status = TaskStatus::Downloading;
                summary.detached_resumed += 1;
            } else {
                task.status = TaskStatus::Paused;
                summary.in_process_paused += 1;
            }
            log::debug!(
                "hub startup normalize: task={} downloader={:?} has_run={} pid={:?} status={:?}->{:?}",
                task.id,
                task.downloader,
                has_run,
                task.run.as_ref().map(|run| run.pid),
                before,
                task.status
            );
        }
    }
    summary
}

/// Reads up to `max_bytes` from the end of a download log and returns up to `max_lines`
/// non-empty lines with ANSI escape sequences stripped. Carriage-return progress updates are
/// split like newlines so the newest hfd progress line is visible.
#[must_use]
pub fn read_log_tail(log_path: &Path, max_bytes: u64, max_lines: usize) -> Vec<String> {
    if max_lines == 0 {
        return Vec::new();
    }
    let Ok(mut file) = File::open(log_path) else {
        return Vec::new();
    };
    let len = file.metadata().map_or(0, |meta| meta.len());
    let start = len.saturating_sub(max_bytes);
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let drop_first = start > 0 && !matches!(buf.first(), Some(b'\n' | b'\r'));
    let text = String::from_utf8_lossy(&buf);
    let cleaned = strip_ansi_and_controls(&text);
    let mut lines: Vec<String> = cleaned
        .split(['\n', '\r'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    // When we seeked into the middle of a line, drop the possibly truncated leading fragment.
    if drop_first && !lines.is_empty() {
        lines.remove(0);
    }
    if lines.len() > max_lines {
        lines.drain(0..lines.len() - max_lines);
    }
    lines
}

fn strip_ansi_and_controls(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\u{1b}' => {
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                } else if chars.peek() == Some(&']') {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' {
                            break;
                        }
                        if c == '\u{1b}' {
                            let _ = chars.next();
                            break;
                        }
                    }
                }
            }
            '\n' | '\r' | '\t' => out.push(ch),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use tempfile::TempDir;

    use super::{
        RunDecision, RunEvidence, cleanup_run_artifacts, decide_run, normalize_loaded_tasks,
        read_exit_code, read_log_tail, run_dir, run_exit_path, run_log_path, run_script_path,
        should_fallback_to_http,
    };
    use crate::manager::{DetachedRun, DownloadTask, ExpectedFile, TaskStatus};

    fn task_with(files: usize, status: TaskStatus, has_run: bool) -> DownloadTask {
        let mut task = DownloadTask::queued("task-1", "org/repo", PathBuf::from("."));
        task.files = (0..files)
            .map(|idx| ExpectedFile::new(format!("file-{idx}.basalt"), "https://example/file"))
            .collect();
        task.status = status;
        if has_run {
            task.run = Some(DetachedRun {
                pid: 4242,
                job_name: "Local\\BasaltUI-Download-test-1".to_owned(),
                process_created_unix_ms: 1,
                log_file: PathBuf::from("download.log"),
                exit_file: PathBuf::from("download.exit"),
                started_unix_ms: 0,
            });
        }
        task
    }

    #[test]
    fn http_fallback_applies_only_to_failed_single_file_downloading_tasks() {
        let single_downloading = task_with(1, TaskStatus::Downloading, true);
        assert!(should_fallback_to_http(
            &single_downloading,
            RunDecision::Paused { exit_code: Some(7) }
        ));
        assert!(should_fallback_to_http(
            &single_downloading,
            RunDecision::Paused { exit_code: None }
        ));
        assert!(!should_fallback_to_http(
            &single_downloading,
            RunDecision::Paused { exit_code: Some(0) }
        ));
        assert!(!should_fallback_to_http(
            &single_downloading,
            RunDecision::Verify
        ));
        assert!(!should_fallback_to_http(
            &single_downloading,
            RunDecision::Adopted
        ));

        let multi_file = task_with(2, TaskStatus::Downloading, true);
        assert!(!should_fallback_to_http(
            &multi_file,
            RunDecision::Paused { exit_code: Some(7) }
        ));
        let no_files = task_with(0, TaskStatus::Downloading, true);
        assert!(!should_fallback_to_http(
            &no_files,
            RunDecision::Paused { exit_code: Some(7) }
        ));

        for status in [
            TaskStatus::Paused,
            TaskStatus::Cancelled,
            TaskStatus::Failed,
            TaskStatus::Completed,
        ] {
            let task = task_with(1, status, true);
            assert!(
                !should_fallback_to_http(&task, RunDecision::Paused { exit_code: Some(7) }),
                "explicit/non-downloading status {status:?} must not auto-fallback"
            );
        }
    }

    #[test]
    fn apply_http_fallback_state_clears_run_switches_downloader_and_roundtrips_store() {
        let temp = TempDir::new().expect("tempdir");
        let store_path = temp.path().join("downloads.json");
        let mut task = task_with(1, TaskStatus::Downloading, true);
        task.runner_label = "hf CLI".to_owned();
        task.error = Some("wrapper failed".to_owned());
        assert!(super::apply_http_fallback_state(&mut task));
        assert_eq!(task.downloader, crate::manager::DownloaderKind::BuiltinHttp);
        assert_eq!(task.status, TaskStatus::Downloading);
        assert!(task.run.is_none());
        assert!(task.error.is_none());

        let mut store = crate::manager::DownloadStore::default();
        store.upsert(task);
        store.save(&store_path).expect("save store");
        let mut loaded = crate::manager::DownloadStore::load(&store_path);
        assert_eq!(loaded.tasks.len(), 1);
        assert_eq!(
            loaded.tasks[0].downloader,
            crate::manager::DownloaderKind::BuiltinHttp
        );
        assert!(loaded.tasks[0].run.is_none());
        let summary = normalize_loaded_tasks(&mut loaded.tasks);
        assert_eq!(summary.in_process_paused, 1);
        assert_eq!(loaded.tasks[0].status, TaskStatus::Paused);
        assert_eq!(
            loaded.tasks[0].downloader,
            crate::manager::DownloaderKind::BuiltinHttp
        );

        let mut multi = task_with(2, TaskStatus::Downloading, true);
        assert!(!super::apply_http_fallback_state(&mut multi));
        assert_eq!(
            multi.downloader,
            crate::manager::DownloaderKind::Auto,
            "ineligible task must stay untouched"
        );
    }

    #[test]
    fn startup_normalization_keeps_detached_runs_and_pauses_in_process_tasks() {
        let mut tasks = vec![
            task_with(1, TaskStatus::Downloading, true),
            task_with(1, TaskStatus::Downloading, false),
            task_with(1, TaskStatus::Verifying, false),
            task_with(1, TaskStatus::Verifying, true),
            task_with(1, TaskStatus::Paused, true),
            task_with(1, TaskStatus::Completed, false),
        ];
        let summary = normalize_loaded_tasks(&mut tasks);
        assert_eq!(summary.detached_resumed, 2);
        assert_eq!(summary.in_process_paused, 2);
        assert_eq!(tasks[0].status, TaskStatus::Downloading);
        assert_eq!(tasks[1].status, TaskStatus::Paused);
        assert!(tasks[1].run.is_none());
        assert_eq!(tasks[2].status, TaskStatus::Paused);
        assert_eq!(tasks[3].status, TaskStatus::Downloading);
        assert_eq!(tasks[4].status, TaskStatus::Paused);
        assert_eq!(tasks[5].status, TaskStatus::Completed);
    }

    #[test]
    fn decision_adopts_live_process_then_verifies_only_when_complete() {
        assert_eq!(
            decide_run(RunEvidence {
                process_alive: true,
                exit_code: None,
                artifacts_ready: false,
            }),
            RunDecision::Adopted
        );
        assert_eq!(
            decide_run(RunEvidence {
                process_alive: false,
                exit_code: Some(0),
                artifacts_ready: false,
            }),
            RunDecision::Verify
        );
        assert_eq!(
            decide_run(RunEvidence {
                process_alive: false,
                exit_code: None,
                artifacts_ready: true,
            }),
            RunDecision::Verify,
            "artifact evidence covers a lost exit marker"
        );
        assert_eq!(
            decide_run(RunEvidence {
                process_alive: false,
                exit_code: Some(7),
                artifacts_ready: false,
            }),
            RunDecision::Paused { exit_code: Some(7) }
        );
        assert_eq!(
            decide_run(RunEvidence {
                process_alive: false,
                exit_code: None,
                artifacts_ready: false,
            }),
            RunDecision::Paused { exit_code: None }
        );
    }

    #[test]
    fn reads_trimmed_exit_codes_and_rejects_missing_or_garbage() {
        let temp = TempDir::new().expect("tempdir");
        let exit = temp.path().join("download.exit");
        assert_eq!(read_exit_code(&exit), None);
        fs::write(&exit, "0\n").expect("write");
        assert_eq!(read_exit_code(&exit), Some(0));
        fs::write(&exit, "  17  ").expect("write");
        assert_eq!(read_exit_code(&exit), Some(17));
        fs::write(&exit, "not-a-code").expect("write");
        assert_eq!(read_exit_code(&exit), None);
    }

    #[test]
    fn log_tail_strips_ansi_splits_cr_and_keeps_last_lines() {
        let temp = TempDir::new().expect("tempdir");
        let log = temp.path().join("download.log");
        let body = "[download] source: hf-mirror.com\r\n\u{1b}[32m[ 10%]\u{1b}[0m 1/1 files\r\u{1b}[K\u{1b}[2m[ 42%]\u{1b}[0m 18.0GB/41.56GB\n\nlast line\n";
        fs::write(&log, body).expect("write log");
        let lines = read_log_tail(&log, 8192, 2);
        assert_eq!(
            lines,
            vec!["[ 42%] 18.0GB/41.56GB".to_string(), "last line".to_string(),]
        );
    }

    #[test]
    fn log_tail_reads_from_end_and_respects_limits() {
        let temp = TempDir::new().expect("tempdir");
        let log = temp.path().join("download.log");
        fs::write(&log, "line-1\nline-2\nline-3\nline-4\n").expect("write log");
        let all = read_log_tail(&log, 8192, 2);
        assert_eq!(all, vec!["line-3".to_string(), "line-4".to_string()]);
        let tiny = read_log_tail(&log, 8, 10);
        assert_eq!(tiny, vec!["line-4".to_string()]);
        assert!(read_log_tail(&temp.path().join("missing.log"), 64, 4).is_empty());
    }

    #[test]
    fn cleanup_removes_script_and_exit_but_keeps_log() {
        let temp = TempDir::new().expect("tempdir");
        let local_dir = temp.path();
        fs::create_dir_all(run_dir(local_dir)).expect("run dir");
        fs::write(run_script_path(local_dir), "#!/usr/bin/env bash\n").expect("script");
        fs::write(run_exit_path(local_dir), "0\n").expect("exit");
        fs::write(run_log_path(local_dir), "log\n").expect("log");
        cleanup_run_artifacts(local_dir);
        assert!(!run_script_path(local_dir).exists());
        assert!(!run_exit_path(local_dir).exists());
        assert!(run_log_path(local_dir).exists());
    }
}
