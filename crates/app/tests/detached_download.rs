//! End-to-end lifecycle tests for detached CLI downloads (fake hf CLI + real Git Bash).

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use basalt_core::{DownloadSourceKind, DownloadSourcePref};
use basalt_engines::toolchain::{
    CliAuthStatus, CliDownloadRequest, PreferredDownloader, ToolAvailability, ToolchainReport,
    prepare_detached_cli_download,
};
use basalt_hub::manager::{
    DetachedRun, DownloadTask, DownloaderKind, ExpectedFile, HashVerifyState, TaskStatus,
    cleanup_cli_partials_for_http, detect_external_files_ready, verify_task_hashes,
};
use basalt_hub::runs::{
    RunDecision, apply_http_fallback_state, cleanup_run_artifacts, read_exit_code, read_log_tail,
    reconcile_task, run_dir, run_exit_path, run_job_name, run_log_path, run_script_path,
    should_fallback_to_http,
};
use basalt_platform::job::{
    is_pid_alive, process_creation_unix_ms, process_is_same, spawn_detached_command, terminate_job,
};

const PAYLOAD: &str = "detached-payload";
const PAYLOAD_SHA256: &str = "d02fce3cdb60fef9ca77e7e7477257ecb5b8c844803d202849242953c7b47045";

fn forward(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn wait_until(timeout_ms: u64, mut predicate: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(timeout_ms) {
        if predicate() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Finds a non-WSL Bash without running the full (network-probing) toolchain probe.
fn find_git_bash() -> Option<String> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            candidates.push(dir.join(if cfg!(windows) { "bash.exe" } else { "bash" }));
        }
    }
    #[cfg(windows)]
    for base in [r"C:\Program Files\Git", r"C:\Program Files (x86)\Git"] {
        candidates.push(Path::new(base).join(r"bin\bash.exe"));
        candidates.push(Path::new(base).join(r"usr\bin\bash.exe"));
    }
    candidates
        .into_iter()
        .find(|path| {
            let lower = path.to_string_lossy().to_ascii_lowercase();
            path.is_file()
                && !lower.contains("\\windows\\system32\\bash.exe")
                && !lower.contains("\\windows\\syswow64\\bash.exe")
                && !lower.contains("\\windowsapps\\bash.exe")
        })
        .map(|path| path.to_string_lossy().into_owned())
}

fn test_report(git_bash_location: String) -> ToolchainReport {
    ToolchainReport {
        gh: ToolAvailability::Missing,
        uv: ToolAvailability::Missing,
        uvx: ToolAvailability::Missing,
        git_bash: ToolAvailability::Installed {
            location: git_bash_location,
            detail: None,
        },
        hf: ToolAvailability::Missing,
        hfd: ToolAvailability::Missing,
        hfd_script_without_bash: None,
        aria2c: ToolAvailability::Missing,
        modelscope: ToolAvailability::Missing,
        gh_auth: CliAuthStatus::Unavailable {
            reason: "test".to_owned(),
        },
        hf_auth: CliAuthStatus::Unavailable {
            reason: "test".to_owned(),
        },
    }
}

struct Harness {
    _temp: tempfile::TempDir,
    local_dir: PathBuf,
    task: DownloadTask,
}

fn start_fake_download(script_body: &str) -> Option<Harness> {
    let git_bash = find_git_bash()?;
    let mut report = test_report(git_bash);
    let temp = tempfile::TempDir::new().expect("tempdir");
    let fake_cli = temp.path().join("fake_hf.sh");
    fs::write(&fake_cli, script_body.as_bytes()).expect("write fake hf");

    report.hf = ToolAvailability::Installed {
        location: forward(&fake_cli),
        detail: None,
    };
    let local_dir = temp.path().join("models").join("owner-repo");
    fs::create_dir_all(&local_dir).expect("local dir");
    let run_dir_path = run_dir(&local_dir);
    fs::create_dir_all(&run_dir_path).expect("run dir");

    let script_path = run_script_path(&local_dir);
    let log_path = run_log_path(&local_dir);
    let exit_path = run_exit_path(&local_dir);
    let req = CliDownloadRequest {
        repo_id: "owner/repo".to_owned(),
        include_files: vec!["model.basalt".to_owned()],
        local_dir: local_dir.clone(),
        sources: vec![DownloadSourcePref {
            source: DownloadSourceKind::HfMirror,
            enabled: true,
        }],
        preferred_downloader: PreferredDownloader::HfCli,
    };
    let prepared = prepare_detached_cli_download(&req, &report, &script_path, &exit_path)
        .expect("detached plan with Git Bash and fake hf");
    fs::write(&script_path, prepared.script_body.as_bytes()).expect("write wrapper");
    let job_name = run_job_name("detached-test", u64::from(std::process::id()));
    let pid = spawn_detached_command(
        &prepared.program,
        &prepared.args,
        None,
        &log_path,
        &job_name,
    )
    .expect("spawn detached fake download");
    let run = DetachedRun {
        pid,
        job_name,
        process_created_unix_ms: process_creation_unix_ms(pid).unwrap_or(0),
        log_file: log_path,
        exit_file: exit_path,
        started_unix_ms: 0,
    };
    let task = DownloadTask {
        id: "dl-test".to_owned(),
        repo_id: "owner/repo".to_owned(),
        source_label: "hf-mirror.com".to_owned(),
        using_mirror: true,
        downloader: DownloaderKind::HfCli,
        runner_label: prepared.runner_label,
        local_dir: local_dir.clone(),
        full_repo: false,
        files: vec![ExpectedFile {
            filename: "model.basalt".to_owned(),
            size_bytes: Some(PAYLOAD.len() as u64),
            expected_sha256: Some(PAYLOAD_SHA256.to_owned()),
            download_url: "https://hf-mirror.com/owner/repo/resolve/main/model.basalt".to_owned(),
        }],
        status: TaskStatus::Downloading,
        hash_state: HashVerifyState::Pending,
        hash_detail: None,
        error: None,
        created_unix_ms: 0,
        run: Some(run),
    };
    Some(Harness {
        _temp: temp,
        local_dir,
        task,
    })
}

#[test]
fn detached_download_runs_to_completion_and_verifies() {
    let script = format!(
        "#!/usr/bin/env bash\nout=''\nprev=''\nfor a in \"$@\"; do\n  if [ \"$prev\" = \"--local-dir\" ]; then out=\"$a\"; fi\n  prev=\"$a\"\ndone\nprintf '{PAYLOAD}' > \"$out/model.basalt\"\nexit 0\n"
    );
    let Some(harness) = start_fake_download(&script) else {
        return;
    };
    let run = harness.task.run.as_ref().expect("run record");
    assert!(
        wait_until(10_000, || read_exit_code(&run.exit_file).is_some()),
        "wrapper must write its exit marker"
    );
    assert_eq!(read_exit_code(&run.exit_file), Some(0));
    assert!(wait_until(5_000, || !process_is_same(
        run.pid,
        run.process_created_unix_ms
    )));
    assert!(detect_external_files_ready(&harness.task));
    assert_eq!(
        reconcile_task(&harness.task, false),
        Some(RunDecision::Verify)
    );
    let outcome = verify_task_hashes(&harness.task);
    assert_eq!(outcome.state, HashVerifyState::Verified);

    let log = read_log_tail(&run.log_file, 8192, 20).join("\n");
    assert!(log.contains("[download] source: hf-mirror.com | runner: hf CLI"));
    assert!(log.contains("[download] completed: hf-mirror.com (hf CLI)"));
    cleanup_run_artifacts(&harness.local_dir);
    assert!(!run_exit_path(&harness.local_dir).exists());
    assert!(!run_script_path(&harness.local_dir).exists());
    assert!(run_log_path(&harness.local_dir).exists());
}

#[test]
fn in_progress_wrapper_is_adopted_and_pause_kills_the_whole_tree() {
    let script = "#!/usr/bin/env bash\nout=''\nprev=''\nfor a in \"$@\"; do\n  if [ \"$prev\" = \"--local-dir\" ]; then out=\"$a\"; fi\n  prev=\"$a\"\ndone\nprintf 'detached-payload' > \"$out/model.basalt\"\nprintf 'control' > \"$out/model.basalt.aria2\"\nsleep 30 & child=$!\ncat /proc/$child/winpid > \"$out/child.winpid\"\nwait $child\nexit 0\n";
    let Some(harness) = start_fake_download(script) else {
        return;
    };
    let run = harness.task.run.clone().expect("run record");
    let model_file = harness.local_dir.join("model.basalt");
    let sidecar = harness.local_dir.join("model.basalt.aria2");
    let child_winpid_file = harness.local_dir.join("child.winpid");
    assert!(
        wait_until(10_000, || {
            model_file.is_file()
                && sidecar.is_file()
                && fs::metadata(&child_winpid_file).is_ok_and(|meta| meta.len() > 0)
        }),
        "fake downloader must produce the sparse-style file, .aria2 sidecar and child pid"
    );
    assert!(process_is_same(run.pid, run.process_created_unix_ms));
    assert_eq!(
        reconcile_task(&harness.task, true),
        Some(RunDecision::Adopted),
        "live process is adopted"
    );
    assert!(
        !detect_external_files_ready(&harness.task),
        "full-size file with .aria2 sidecar is still in progress"
    );

    // Pause/cancel path: the named job must kill the whole tree, including MSYS descendants
    // that are reparented away from the wrapper PID.
    assert!(
        terminate_job(&run.job_name),
        "named download job must still be openable"
    );
    assert!(wait_until(5_000, || !process_is_same(
        run.pid,
        run.process_created_unix_ms
    )));
    let child_pid = fs::read_to_string(&child_winpid_file)
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .expect("fake child shell must record its Windows PID");
    assert!(
        wait_until(3_000, || !is_pid_alive(child_pid)),
        "named job termination must kill child shells too (child winpid {child_pid})"
    );
    assert_eq!(
        reconcile_task(&harness.task, false),
        Some(RunDecision::Paused { exit_code: None }),
        "dead incomplete run pauses with partial files retained"
    );
    assert!(sidecar.is_file(), "sidecar kept for resume");
    assert!(!run_exit_path(&harness.task.local_dir).exists());
}

#[test]
fn failed_detached_wrapper_is_eligible_for_http_fallback_and_cleans_cli_partials() {
    let script = "#!/usr/bin/env bash\necho 'simulated CLI failure' >&2\nexit 7\n";
    let Some(harness) = start_fake_download(script) else {
        return;
    };
    let run = harness.task.run.as_ref().expect("run record");
    assert!(
        wait_until(10_000, || read_exit_code(&run.exit_file).is_some()),
        "failing wrapper must write its exit marker"
    );
    assert_eq!(read_exit_code(&run.exit_file), Some(7));
    assert!(wait_until(5_000, || !process_is_same(
        run.pid,
        run.process_created_unix_ms
    )));
    let decision = reconcile_task(&harness.task, false).expect("decision");
    assert_eq!(decision, RunDecision::Paused { exit_code: Some(7) });
    assert!(should_fallback_to_http(&harness.task, decision));

    let stale = harness.local_dir.join("model.basalt");
    let sidecar = harness.local_dir.join("model.basalt.aria2");
    fs::write(&stale, b"incomplete sparse file").expect("write stale target");
    fs::write(&sidecar, b"aria2 control").expect("write stale sidecar");
    let removed = cleanup_cli_partials_for_http(&harness.task);
    assert!(removed.contains(&stale));
    assert!(removed.contains(&sidecar));
    assert!(!stale.exists());
    assert!(!sidecar.exists());

    let mut fallback = harness.task.clone();
    assert!(apply_http_fallback_state(&mut fallback));
    assert_eq!(fallback.downloader, DownloaderKind::BuiltinHttp);
    assert_eq!(fallback.status, TaskStatus::Downloading);
    assert!(fallback.run.is_none());
    assert!(fallback.error.is_none());
}
