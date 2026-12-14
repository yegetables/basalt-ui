//! Integration test for detached CLI failure -> HTTP fallback -> restart -> manual range resume.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::Duration;

use parking_lot::Mutex;

use basalt_hub::download::{download_file_resumable, sha256_file};
use basalt_hub::manager::{
    DetachedRun, DownloadStore, DownloadTask, DownloaderKind, ExpectedFile, TaskStatus,
    cleanup_cli_partials_for_http, prepare_task_directory,
};
use basalt_hub::runs::{
    RunDecision, apply_http_fallback_state, normalize_loaded_tasks, should_fallback_to_http,
};

type RangeLog = Arc<Mutex<Vec<Option<String>>>>;

fn spawn_interrupting_server(
    payload: Vec<u8>,
    cut_bytes: usize,
) -> (u16, RangeLog, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind server");
    let addr = listener.local_addr().expect("server addr");
    let range_log: RangeLog = Arc::new(Mutex::new(Vec::new()));
    let range_log_writer = Arc::clone(&range_log);
    let handle = thread::spawn(move || {
        for index in 0..2 {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut raw = Vec::new();
            let mut buf = [0u8; 1024];
            loop {
                let read = stream.read(&mut buf).expect("read request");
                if read == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..read]);
                if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let head = String::from_utf8_lossy(&raw);
            let range = head.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("range")
                    .then(|| value.trim().to_owned())
            });
            range_log_writer.lock().push(range.clone());
            if index == 0 {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                stream.write_all(header.as_bytes()).expect("write header");
                let end = cut_bytes.min(payload.len().saturating_sub(1));
                stream.write_all(&payload[..end]).expect("write prefix");
                stream.flush().expect("flush prefix");
                thread::sleep(Duration::from_millis(30));
                drop(stream);
            } else {
                let start = range
                    .as_deref()
                    .and_then(|value| value.strip_prefix("bytes="))
                    .and_then(|value| value.split('-').next())
                    .and_then(|value| value.parse::<usize>().ok())
                    .expect("resume request must carry Range: bytes=N-");
                assert!(start <= payload.len());
                let body = &payload[start..];
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                    body.len(),
                    start,
                    payload.len().saturating_sub(1),
                    payload.len()
                );
                stream
                    .write_all(header.as_bytes())
                    .expect("write resume header");
                stream.write_all(body).expect("write resume body");
                stream.flush().expect("flush resume body");
            }
        }
    });
    (addr.port(), range_log, handle)
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end test covers CLI cleanup, fallback state, restart recovery, and Range resume"
)]
fn detached_failure_switches_to_http_and_restart_resume_uses_part_range() {
    let temp = tempfile::TempDir::new().expect("tempdir");
    let local_dir = temp.path().join("models").join("owner-repo");
    prepare_task_directory(&local_dir, "owner/repo").expect("prepare task dir");
    let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let cut_bytes = 65_536;
    let (port, range_log, server) = spawn_interrupting_server(payload.clone(), cut_bytes);
    let url = format!("http://127.0.0.1:{port}/model.basalt");
    let reference = temp.path().join("reference.bin");
    fs::write(&reference, &payload).expect("write reference");
    let sha = sha256_file(&reference).expect("reference sha");

    let mut task = DownloadTask::queued("fallback-task", "owner/repo", local_dir.clone());
    task.source_label = "hf-mirror.com".to_owned();
    task.downloader = DownloaderKind::HfCli;
    task.runner_label = "hf CLI".to_owned();
    task.files = vec![ExpectedFile {
        filename: "model.basalt".to_owned(),
        size_bytes: Some(payload.len() as u64),
        expected_sha256: Some(sha.clone()),
        download_url: url.clone(),
    }];
    task.status = TaskStatus::Downloading;
    task.run = Some(DetachedRun {
        pid: 99_999,
        job_name: "Local\\BasaltUI-Download-fallback-test".to_owned(),
        process_created_unix_ms: 1,
        log_file: local_dir.join(".basalt-download").join("download.log"),
        exit_file: local_dir.join(".basalt-download").join("download.exit"),
        started_unix_ms: 0,
    });

    // Stale CLI sparse artifact + aria2 control must be removed before HTTP fallback.
    let stale = local_dir.join("model.basalt");
    let stale_aria2 = local_dir.join("model.basalt.aria2");
    let unrelated = local_dir.join("keep.txt");
    fs::write(&stale, b"sparse-incomplete").expect("stale file");
    fs::write(&stale_aria2, b"control").expect("stale aria2");
    fs::write(&unrelated, b"keep").expect("unrelated");
    assert!(should_fallback_to_http(
        &task,
        RunDecision::Paused { exit_code: Some(7) }
    ));
    let removed = cleanup_cli_partials_for_http(&task);
    assert!(removed.contains(&stale));
    assert!(removed.contains(&stale_aria2));
    assert!(!stale.exists());
    assert!(!stale_aria2.exists());
    assert!(unrelated.is_file(), "unrelated files must stay untouched");

    // Persist the fallback decision exactly as the UI does before launching HTTP.
    assert!(apply_http_fallback_state(&mut task));
    task.runner_label = "Built-in HTTP".to_owned();
    let store_path = temp.path().join("downloads.json");
    let mut store = DownloadStore::default();
    store.upsert(task.clone());
    store.save(&store_path).expect("persist store");

    // First HTTP attempt is interrupted mid-transfer (simulates the desktop exiting).
    let dest = local_dir.join("model.basalt");
    let checkpoint_path = local_dir.join("model.basalt.part");
    let cancel_first = Arc::new(AtomicBool::new(false));
    let first = download_file_resumable(&url, &dest, Some(&sha), cancel_first, |_| {});
    assert!(first.is_err(), "interrupted HTTP transfer must fail");
    let checkpoint_bytes = fs::metadata(&checkpoint_path)
        .expect("partial checkpoint must exist")
        .len();
    assert!(
        checkpoint_bytes > 0,
        "partial checkpoint must contain received bytes"
    );
    assert!(
        checkpoint_bytes < payload.len() as u64,
        "partial checkpoint must be incomplete"
    );
    assert!(
        !dest.exists(),
        "final file must not exist after interruption"
    );

    // Simulate desktop restart: reload persisted store and normalize active HTTP task to Paused.
    let mut restarted = DownloadStore::load(&store_path);
    assert_eq!(restarted.tasks.len(), 1);
    assert_eq!(restarted.tasks[0].downloader, DownloaderKind::BuiltinHttp);
    assert!(restarted.tasks[0].run.is_none());
    let summary = normalize_loaded_tasks(&mut restarted.tasks);
    assert_eq!(summary.in_process_paused, 1);
    assert_eq!(restarted.tasks[0].status, TaskStatus::Paused);
    assert_eq!(restarted.tasks[0].downloader, DownloaderKind::BuiltinHttp);

    // Manual resume: downloader is still BuiltinHttp, so it must resume from .part via Range.
    let mut resumed = restarted.tasks[0].clone();
    resumed.status = TaskStatus::Downloading;
    resumed.error = None;
    assert_eq!(resumed.downloader, DownloaderKind::BuiltinHttp);
    let cancel_second = Arc::new(AtomicBool::new(false));
    let second = download_file_resumable(&url, &dest, Some(&sha), cancel_second, |_| {});
    assert!(second.is_ok(), "manual resume failed: {second:?}");
    assert_eq!(fs::read(&dest).expect("read final"), payload);
    assert!(
        !checkpoint_path.exists(),
        "part file is renamed into place after completion"
    );
    assert_eq!(sha256_file(&dest).expect("final sha"), sha);
    assert!(unrelated.is_file());
    assert!(local_dir.is_dir());

    server.join().expect("server thread");
    let requests = range_log.lock().clone();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].is_none(), "first request has no Range header");
    assert_eq!(
        requests[1].as_deref(),
        Some(format!("bytes={checkpoint_bytes}-").as_str()),
        "manual resume must send Range starting from the persisted .part bytes"
    );
    drop(temp);
}
