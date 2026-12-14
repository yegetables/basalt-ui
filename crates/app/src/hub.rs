//! Native GPUI Model Hub & Download Manager pane:
//! - Unified search & direct repo/URL input (fuzzy keyword search OR direct `owner/repo` /
//!   HuggingFace / hf-mirror / ModelScope URL parsing that skips search straight to file selection)
//! - Optional on-demand `README.md` preview
//! - Free multi-file selection (default full repo) with raw file size & copy direct URL (no MoE VRAM guess)
//! - On-demand download confirmation with explicit source (mirror vs official) & downloader choice
//! - Persistent Download Manager (`profile/downloads.json`): pause, resume, cancel, copy URL,
//!   open folder, pre-created directory with `.basalt-download.part` placeholder for external
//!   downloaders, automatic drop-in detection, SHA-256 verification before library import, and
//!   delete confirmation modal with optional "also delete local files" checkbox.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use basalt_core::{DownloadSourceKind, DownloadSourcePref, resolve_repo_local_dir};
use basalt_engines::toolchain::{
    CliDownloadRequest, CliDownloadResult, DetachedCliDownload, PreferredDownloader,
    ToolchainReport, plan_model_download, prepare_detached_cli_download, run_priority_cli_download,
};
use basalt_hub::download::{DownloadProgress, DownloadStage, spawn_download_file};
use basalt_hub::manager::{
    DetachedRun, DownloadStore, DownloadTask, DownloaderKind, ExpectedFile, HashCheckOutcome,
    HashVerifyState, TaskStatus, cleanup_cli_partials_for_http, cleanup_placeholder,
    detect_external_files_ready, new_task_id, prepare_task_directory, verify_task_hashes,
};
use basalt_hub::runs::{
    RunDecision, apply_http_fallback_state, cleanup_run_artifacts, normalize_loaded_tasks,
    read_exit_code, read_log_tail, reconcile_task, run_dir, run_exit_path, run_job_name,
    run_log_path, run_script_path, should_fallback_to_http,
};
use basalt_hub::search::{
    HubFile, HubModel, HubSort, HubSource, parse_direct_repo_input, repo_web_url,
    spawn_fetch_readme, spawn_list_repo_files, spawn_search_combined, spawn_search_models_sorted,
};
use basalt_platform::dialog::{open_url_in_browser, reveal_in_file_manager};
use basalt_platform::job::{
    process_creation_unix_ms, process_is_same, spawn_detached_command, terminate_job,
    terminate_process_tree,
};
use basalt_ui::components::{
    Button, ButtonSize, ButtonVariant, Card, SegmentOption, segmented_track,
};
use basalt_ui::text_input::TextInput;
use basalt_ui::theme;
use gpui::{
    AppContext, ClipboardItem, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    Render, ScrollHandle, StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder,
};
use parking_lot::Mutex;
use rust_i18n::t;

const SEARCH_LIMIT: usize = 48;
const RESULTS_PER_PAGE: usize = 8;
const FILES_LIMIT: usize = 120;
const MAX_CLI_LOG_LINES: usize = 40;
const MIB: f64 = 1024.0 * 1024.0;
const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

type SearchSlot = Arc<Mutex<Option<Result<Vec<HubModel>, String>>>>;
type FilesSlot = Arc<Mutex<Option<Result<Vec<HubFile>, String>>>>;
type ReadmeSlot = Arc<Mutex<Option<Result<String, String>>>>;
type CliResultSlot = Arc<Mutex<Option<(String, Result<CliDownloadResult, String>)>>>;
type VerifyResultSlot = Arc<Mutex<Option<(String, HashCheckOutcome)>>>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SearchScope {
    #[default]
    Combined,
    ModelScope,
    HfMirror,
    HuggingFace,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum DownloadRouteMode {
    #[default]
    PriorityAuto,
    ModelScope,
    HfMirror,
    HuggingFace,
}

struct ActiveHttpRun {
    task_id: String,
    filename: String,
    progress: DownloadProgress,
    cancel: Arc<AtomicBool>,
    pausing: bool,
    notified_verify: bool,
}

struct ActiveCliRun {
    task_id: String,
    running: bool,
    pausing: bool,
    logs: Vec<String>,
    cancel: Arc<AtomicBool>,
    fallback_file: Option<HubFile>,
}

/// Interactive Model Hub & persistent Download Manager embedded inside the Models tab.
#[expect(
    clippy::struct_excessive_bools,
    reason = "tracks independent async loading, foldouts, and delete-confirmation checkbox states"
)]
pub(crate) struct HubPane {
    search_scope: SearchScope,
    search_sort: HubSort,
    source: HubSource,
    route_mode: DownloadRouteMode,
    downloader_kind: DownloaderKind,
    search_input: Entity<TextInput>,
    searching: bool,
    loading_files: bool,
    search_results: Vec<HubModel>,
    results_page: usize,
    results_collapsed: bool,
    selected_repo: Option<String>,
    repo_files: Vec<HubFile>,
    files_collapsed: bool,
    selected_files: BTreeSet<String>,
    full_repo_mode: bool,
    readme_open: bool,
    readme_loading: bool,
    readme_content: Option<Result<String, String>>,
    readme_scroll: ScrollHandle,
    download_sheet_open: bool,
    store: DownloadStore,
    store_path: Option<PathBuf>,
    delete_confirm_id: Option<String>,
    delete_confirm_files: bool,
    notice: Option<String>,
    active_http: Option<ActiveHttpRun>,
    active_cli: Option<ActiveCliRun>,
    pending_search: SearchSlot,
    pending_files: FilesSlot,
    pending_readme: ReadmeSlot,
    pending_progress: Arc<Mutex<Option<DownloadProgress>>>,
    pending_cli_logs: Arc<Mutex<Vec<String>>>,
    pending_cli_result: CliResultSlot,
    pending_verify: VerifyResultSlot,
    completed_downloads: Arc<Mutex<Vec<PathBuf>>>,
    target_dir: Arc<Mutex<PathBuf>>,
    download_dir_configured: Arc<AtomicBool>,
    open_settings_requested: Arc<AtomicBool>,
    download_sources: Arc<Mutex<Vec<DownloadSourcePref>>>,
    toolchain_report: Arc<Mutex<Option<ToolchainReport>>>,
    external_poll_ticks: u32,
}

impl HubPane {
    #[expect(
        clippy::too_many_lines,
        reason = "initializes hub inputs, persistent download store, and background polling loop"
    )]
    pub(crate) fn new(
        completed_downloads: Arc<Mutex<Vec<PathBuf>>>,
        target_dir: Arc<Mutex<PathBuf>>,
        download_dir_configured: Arc<AtomicBool>,
        open_settings_requested: Arc<AtomicBool>,
        download_sources: Arc<Mutex<Vec<DownloadSourcePref>>>,
        toolchain_report: Arc<Mutex<Option<ToolchainReport>>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let search_input = cx.new(|cx| {
            TextInput::new(
                "hub-search-input",
                "",
                t!("hub.unified_search_placeholder").into_owned(),
                cx,
            )
        });

        let store_path = basalt_platform::paths::downloads_file().ok();
        let mut store = store_path.as_deref().map_or_default(DownloadStore::load);
        // Detached CLI runs are reconciled against their process/log/exit evidence by the poll
        // loop; in-process transfers (built-in HTTP or legacy CLI) cannot survive an app exit, so
        // their unfinished tasks become Paused and resume from their retained `.part` file.
        let normalization = normalize_loaded_tasks(&mut store.tasks);
        log::info!(
            "hub store loaded: path={} tasks={} detached_resumed={} in_process_paused={}",
            store_path
                .as_deref()
                .map_or_else(|| "<memory>".to_owned(), |path| path.display().to_string()),
            store.tasks.len(),
            normalization.detached_resumed,
            normalization.in_process_paused
        );

        let pending_search: SearchSlot = Arc::new(Mutex::new(None));
        let pending_files: FilesSlot = Arc::new(Mutex::new(None));
        let pending_readme: ReadmeSlot = Arc::new(Mutex::new(None));
        let pending_progress: Arc<Mutex<Option<DownloadProgress>>> = Arc::new(Mutex::new(None));
        let pending_cli_logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let pending_cli_result: CliResultSlot = Arc::new(Mutex::new(None));
        let pending_verify: VerifyResultSlot = Arc::new(Mutex::new(None));

        let search_rx = Arc::clone(&pending_search);
        let files_rx = Arc::clone(&pending_files);
        let readme_rx = Arc::clone(&pending_readme);
        let progress_rx = Arc::clone(&pending_progress);
        let cli_logs_rx = Arc::clone(&pending_cli_logs);
        let cli_res_rx = Arc::clone(&pending_cli_result);
        let verify_rx = Arc::clone(&pending_verify);

        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let keep_going = this
                    .update(cx, |pane, cx| {
                        let mut dirty = false;

                        let submitted = pane
                            .search_input
                            .update(cx, |input, _| input.take_submitted());
                        if submitted {
                            pane.trigger_search_or_open(cx);
                            dirty = true;
                        }

                        let search_ready = search_rx.lock().take();
                        if let Some(res) = search_ready {
                            pane.searching = false;
                            match res {
                                Ok(models) => {
                                    pane.search_results = models;
                                    pane.notice = None;
                                }
                                Err(err) => pane.notice = Some(err),
                            }
                            dirty = true;
                        }

                        let files_ready = files_rx.lock().take();
                        if let Some(res) = files_ready {
                            pane.loading_files = false;
                            match res {
                                Ok(files) => {
                                    pane.selected_files =
                                        files.iter().map(|f| f.filename.clone()).collect();
                                    pane.full_repo_mode = true;
                                    pane.repo_files = files;
                                    pane.notice = None;
                                }
                                Err(err) => pane.notice = Some(err),
                            }
                            dirty = true;
                        }

                        let readme_ready = readme_rx.lock().take();
                        if let Some(res) = readme_ready {
                            pane.readme_loading = false;
                            pane.readme_content = Some(res);
                            dirty = true;
                        }

                        let progress_ready = progress_rx.lock().take();
                        if let Some(progress) = progress_ready {
                            let mut trigger_verify: Option<String> = None;
                            let mut status_update: Option<(String, TaskStatus, Option<String>)> =
                                None;
                            if let Some(active) = pane.active_http.as_mut() {
                                let tid = active.task_id.clone();
                                match progress.stage {
                                    DownloadStage::Completed if !active.notified_verify => {
                                        active.notified_verify = true;
                                        log::info!(
                                            "hub http transfer complete: task={} filename={} downloaded_bytes={} -> verifying",
                                            tid,
                                            active.filename,
                                            progress.downloaded_bytes
                                        );
                                        trigger_verify = Some(tid);
                                    }
                                    DownloadStage::Cancelled => {
                                        let next_status = if active.pausing {
                                            TaskStatus::Paused
                                        } else {
                                            TaskStatus::Cancelled
                                        };
                                        log::info!(
                                            "hub http download cancelled: task={} filename={} pausing={} next_status={:?}",
                                            tid,
                                            active.filename,
                                            active.pausing,
                                            next_status
                                        );
                                        status_update = Some((tid, next_status, None));
                                    }
                                    DownloadStage::Failed => {
                                        log::warn!(
                                            "hub http download failed: task={} filename={} error={:?}",
                                            tid,
                                            active.filename,
                                            progress.error
                                        );
                                        status_update =
                                            Some((tid, TaskStatus::Failed, progress.error.clone()));
                                    }
                                    _ => {}
                                }
                                active.progress = progress;
                            }
                            if let Some((tid, st, err)) = status_update {
                                pane.update_task_status(&tid, st, err);
                            }
                            if let Some(tid) = trigger_verify {
                                pane.start_hash_verification(&tid, cx);
                            }
                            dirty = true;
                        }

                        let new_logs: Vec<String> = {
                            let mut buf = cli_logs_rx.lock();
                            if buf.is_empty() {
                                Vec::new()
                            } else {
                                std::mem::take(&mut *buf)
                            }
                        };
                        if !new_logs.is_empty()
                            && let Some(cli) = pane.active_cli.as_mut()
                        {
                            cli.logs.extend(new_logs);
                            if cli.logs.len() > MAX_CLI_LOG_LINES {
                                let drop_n = cli.logs.len() - MAX_CLI_LOG_LINES;
                                cli.logs.drain(0..drop_n);
                            }
                            dirty = true;
                        }

                        let cli_done = cli_res_rx.lock().take();
                        if let Some((tid, res)) = cli_done {
                            let mut http_fallback: Option<HubFile> = None;
                            let mut was_pausing = false;
                            if let Some(cli) = pane.active_cli.as_mut()
                                && cli.task_id == tid
                            {
                                cli.running = false;
                                was_pausing = cli.pausing;
                                if matches!(res, Err(ref e) if e.starts_with("FALLBACK_HTTP:")) {
                                    http_fallback = cli.fallback_file.take();
                                }
                            }
                            match res {
                                Ok(ok) => {
                                    if let Some(task) =
                                        pane.store.tasks.iter_mut().find(|t| t.id == tid)
                                    {
                                        task.runner_label = ok.runner;
                                    }
                                    pane.persist_store();
                                    pane.start_hash_verification(&tid, cx);
                                }
                                Err(err) => {
                                    if was_pausing {
                                        pane.update_task_status(&tid, TaskStatus::Paused, None);
                                    } else if let Some(file) = http_fallback {
                                        let fallback_task = pane
                                            .store
                                            .tasks
                                            .iter()
                                            .find(|task| task.id == tid)
                                            .cloned();
                                        log::info!(
                                            "hub in-process cli fallback: task={} file={} error={err}",
                                            tid,
                                            file.filename
                                        );
                                        pane.notice =
                                            Some(t!("hub.cli_fallback_http").into_owned());
                                        if let Some(task) = fallback_task {
                                            if !pane.switch_task_to_http_fallback(
                                                &task,
                                                "in-process-cli-fallback",
                                                cx,
                                            ) {
                                                pane.launch_http_for_task(tid, &file, cx);
                                            }
                                        } else {
                                            pane.launch_http_for_task(tid, &file, cx);
                                        }
                                    } else if err.contains("取消") || err.contains("cancel") {
                                        pane.update_task_status(&tid, TaskStatus::Cancelled, None);
                                    } else {
                                        pane.update_task_status(
                                            &tid,
                                            TaskStatus::Failed,
                                            Some(err),
                                        );
                                    }
                                }
                            }
                            dirty = true;
                        }

                        let verify_done = verify_rx.lock().take();
                        if let Some((tid, outcome)) = verify_done {
                            pane.apply_hash_verification_outcome(&tid, outcome);
                            dirty = true;
                        }

                        if pane.poll_detached_runs(cx) {
                            dirty = true;
                        }

                        // Periodically check paused/queued tasks for externally dropped files.
                        pane.external_poll_ticks = pane.external_poll_ticks.wrapping_add(1);
                        if pane.external_poll_ticks.is_multiple_of(12) {
                            let ready_id = pane
                                .store
                                .tasks
                                .iter()
                                .find(|t| {
                                    matches!(t.status, TaskStatus::Paused | TaskStatus::Queued)
                                        && detect_external_files_ready(t)
                                })
                                .map(|t| t.id.clone());
                            if let Some(tid) = ready_id {
                                pane.notice =
                                    Some(t!("hub.external_detected_verifying").into_owned());
                                pane.start_hash_verification(&tid, cx);
                                dirty = true;
                            }
                        }

                        if dirty {
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !keep_going {
                    break;
                }
            }
        })
        .detach();

        Self {
            search_scope: SearchScope::Combined,
            search_sort: HubSort::Trending,
            source: HubSource::HfMirror,
            route_mode: DownloadRouteMode::PriorityAuto,
            downloader_kind: DownloaderKind::Auto,
            search_input,
            searching: false,
            loading_files: false,
            search_results: Vec::new(),
            results_page: 0,
            results_collapsed: false,
            selected_repo: None,
            repo_files: Vec::new(),
            files_collapsed: false,
            selected_files: BTreeSet::new(),
            full_repo_mode: true,
            readme_open: false,
            readme_loading: false,
            readme_content: None,
            readme_scroll: ScrollHandle::new(),
            download_sheet_open: false,
            store,
            store_path,
            delete_confirm_id: None,
            delete_confirm_files: false,
            notice: None,
            active_http: None,
            active_cli: None,
            pending_search,
            pending_files,
            pending_readme,
            pending_progress,
            pending_cli_logs,
            pending_cli_result,
            pending_verify,
            completed_downloads,
            target_dir,
            download_dir_configured,
            open_settings_requested,
            download_sources,
            toolchain_report,
            external_poll_ticks: 0,
        }
    }

    fn persist_store(&self) {
        if let Some(path) = &self.store_path {
            let _ = self.store.save(path);
        }
    }

    fn update_task_status(&mut self, id: &str, status: TaskStatus, error: Option<String>) {
        if let Some(task) = self.store.tasks.iter_mut().find(|t| t.id == id) {
            let old_status = task.status;
            let downloader = task.downloader;
            let runner = task.runner_label.clone();
            task.status = status;
            log::info!(
                "hub task status: task={} downloader={:?} runner={} {:?}->{:?} error={:?}",
                id,
                downloader,
                runner,
                old_status,
                status,
                error
            );
            task.error = error;
        }
        self.persist_store();
    }

    fn start_hash_verification(&mut self, task_id: &str, cx: &mut Context<Self>) {
        let Some(task_clone) = self.store.tasks.iter().find(|t| t.id == task_id).cloned() else {
            return;
        };
        self.update_task_status(task_id, TaskStatus::Verifying, None);
        let sink = Arc::clone(&self.pending_verify);
        let tid = task_id.to_owned();
        basalt_platform::spawn_thread("basalt-hub-sha256", move || {
            let outcome = verify_task_hashes(&task_clone);
            *sink.lock() = Some((tid, outcome));
        });
        cx.notify();
    }

    fn apply_hash_verification_outcome(&mut self, task_id: &str, outcome: HashCheckOutcome) {
        let mut import_dir: Option<PathBuf> = None;
        log::info!(
            "hub verify outcome: task={} hash_state={:?} detail={}",
            task_id,
            outcome.state,
            outcome.detail
        );
        if let Some(task) = self.store.tasks.iter_mut().find(|t| t.id == task_id) {
            task.hash_state = outcome.state;
            task.hash_detail = Some(outcome.detail.clone());
            match outcome.state {
                HashVerifyState::Mismatch => {
                    log::warn!(
                        "hub verify mismatch: task={} downloader={:?} runner={} -> HashMismatch",
                        task.id,
                        task.downloader,
                        task.runner_label
                    );
                    task.status = TaskStatus::HashMismatch;
                    task.error = Some(outcome.detail);
                }
                HashVerifyState::Verified
                | HashVerifyState::Unavailable
                | HashVerifyState::Pending => {
                    cleanup_placeholder(&task.local_dir);
                    cleanup_run_artifacts(&task.local_dir);
                    task.run = None;
                    task.status = TaskStatus::Completed;
                    task.error = None;
                    import_dir = Some(task.local_dir.clone());
                }
            }
        }
        self.persist_store();
        if let Some(dir) = import_dir {
            let discovered = discover_basalt_in_dir(&dir);
            log::info!(
                "hub task completed: task={} local_dir={} discovered_models={}",
                task_id,
                dir.display(),
                discovered.len()
            );
            if !discovered.is_empty() {
                self.completed_downloads.lock().extend(discovered);
            }
        }
    }

    /// Reconciles persisted detached CLI runs with live process/exit/artifact evidence.
    ///
    /// Runs on every hub tick so a restarted UI adopts still-running downloads, verifies
    /// downloads that finished while the app was closed, falls back to built-in HTTP for
    /// failed single-file CLI runs, and pauses dead incomplete runs.
    #[expect(
        clippy::too_many_lines,
        reason = "reconciliation logs evidence and handles adopt, verify, pause, and HTTP fallback"
    )]
    fn poll_detached_runs(&mut self, cx: &mut Context<Self>) -> bool {
        let mut dirty = false;
        let candidates: Vec<DownloadTask> = self
            .store
            .tasks
            .iter()
            .filter(|task| {
                task.run.is_some()
                    && matches!(task.status, TaskStatus::Downloading | TaskStatus::Paused)
            })
            .cloned()
            .collect();
        for task in candidates {
            let Some(run) = task.run.as_ref() else {
                continue;
            };
            let alive = process_is_same(run.pid, run.process_created_unix_ms);
            // A paused task with a dead process is left for the external-drop poller; only a
            // still-running process (e.g. a failed job termination) should be adopted again.
            if task.status == TaskStatus::Paused && !alive {
                continue;
            }
            let exit_code = read_exit_code(&run.exit_file);
            let artifacts_ready = detect_external_files_ready(&task);
            let Some(decision) = reconcile_task(&task, alive) else {
                continue;
            };
            log::debug!(
                "hub detached poll: task={} status={:?} downloader={:?} pid={} created_ms={} job={} alive={} exit_code={:?} artifacts_ready={} decision={:?}",
                task.id,
                task.status,
                task.downloader,
                run.pid,
                run.process_created_unix_ms,
                run.job_name,
                alive,
                exit_code,
                artifacts_ready,
                decision
            );
            match decision {
                RunDecision::Adopted => {
                    let active_cli_matches = self
                        .active_cli
                        .as_ref()
                        .is_some_and(|cli| cli.task_id == task.id);
                    let newly_adopted =
                        task.status != TaskStatus::Downloading || !active_cli_matches;
                    if task.status != TaskStatus::Downloading
                        && let Some(record) = self
                            .store
                            .tasks
                            .iter_mut()
                            .find(|record| record.id == task.id)
                    {
                        record.status = TaskStatus::Downloading;
                        record.error = None;
                        self.persist_store();
                        dirty = true;
                    }
                    if newly_adopted {
                        log::info!(
                            "hub detached adopted: task={} downloader={:?} pid={} created_ms={} job={} log={}",
                            task.id,
                            task.downloader,
                            run.pid,
                            run.process_created_unix_ms,
                            run.job_name,
                            run.log_file.display()
                        );
                    }
                    let logs = read_log_tail(&run.log_file, 8192, MAX_CLI_LOG_LINES);
                    match self.active_cli.as_mut() {
                        Some(cli) if cli.task_id == task.id => {
                            cli.running = true;
                            if cli.logs != logs {
                                cli.logs = logs;
                                dirty = true;
                            }
                        }
                        _ => {
                            self.active_cli = Some(ActiveCliRun {
                                task_id: task.id.clone(),
                                running: true,
                                pausing: false,
                                logs,
                                cancel: Arc::new(AtomicBool::new(false)),
                                fallback_file: None,
                            });
                            dirty = true;
                        }
                    }
                }
                RunDecision::Verify => {
                    log::info!(
                        "hub detached finished: task={} downloader={:?} exit_code={:?} artifacts_ready={} -> verifying",
                        task.id,
                        task.downloader,
                        exit_code,
                        artifacts_ready
                    );
                    if self
                        .active_cli
                        .as_ref()
                        .is_some_and(|cli| cli.task_id == task.id)
                    {
                        self.active_cli = None;
                    }
                    self.start_hash_verification(&task.id, cx);
                    dirty = true;
                }
                RunDecision::Paused { exit_code } => {
                    if should_fallback_to_http(&task, decision) {
                        log::info!(
                            "hub detached failed: task={} downloader={:?} exit_code={:?} artifacts_ready={} -> trying built-in HTTP fallback",
                            task.id,
                            task.downloader,
                            exit_code,
                            artifacts_ready
                        );
                        let trigger = format!("detached-exited:{exit_code:?}");
                        if self.switch_task_to_http_fallback(&task, &trigger, cx) {
                            dirty = true;
                            continue;
                        }
                    }
                    log::info!(
                        "hub detached failed: task={} downloader={:?} exit_code={:?} artifacts_ready={} -> paused (http fallback not applicable)",
                        task.id,
                        task.downloader,
                        exit_code,
                        artifacts_ready
                    );
                    if self
                        .active_cli
                        .as_ref()
                        .is_some_and(|cli| cli.task_id == task.id)
                    {
                        self.active_cli = None;
                    }
                    let last_line = read_log_tail(&run.log_file, 4096, 1).pop();
                    let error = match exit_code {
                        Some(0) => None,
                        Some(code) => Some(match last_line {
                            Some(line) => {
                                format!("download process exited with code {code}: {line}")
                            }
                            None => format!("download process exited with code {code}"),
                        }),
                        None => {
                            Some("download process ended before writing an exit code".to_owned())
                        }
                    };
                    self.update_task_status(&task.id, TaskStatus::Paused, error);
                    dirty = true;
                }
            }
        }
        dirty
    }

    fn effective_sources(&self) -> Vec<DownloadSourcePref> {
        match self.route_mode {
            DownloadRouteMode::PriorityAuto => self.download_sources.lock().clone(),
            DownloadRouteMode::ModelScope => vec![DownloadSourcePref {
                source: DownloadSourceKind::ModelScope,
                enabled: true,
            }],
            DownloadRouteMode::HfMirror => vec![DownloadSourcePref {
                source: DownloadSourceKind::HfMirror,
                enabled: true,
            }],
            DownloadRouteMode::HuggingFace => vec![DownloadSourcePref {
                source: DownloadSourceKind::HuggingFace,
                enabled: true,
            }],
        }
    }

    fn source_summary(&self) -> (String, bool) {
        match self.route_mode {
            DownloadRouteMode::PriorityAuto => {
                let first = self
                    .download_sources
                    .lock()
                    .iter()
                    .find(|s| s.enabled)
                    .map(|s| s.source);
                match first {
                    Some(DownloadSourceKind::ModelScope) => {
                        ("优先级自动 (优先 ModelScope 国内镜像)".to_owned(), true)
                    }
                    Some(DownloadSourceKind::HfMirror) => {
                        ("优先级自动 (优先 hf-mirror.com 镜像)".to_owned(), true)
                    }
                    Some(DownloadSourceKind::HuggingFace) => {
                        ("优先级自动 (优先 HuggingFace 官方)".to_owned(), false)
                    }
                    None => ("未启用下载源".to_owned(), false),
                }
            }
            DownloadRouteMode::ModelScope => ("ModelScope (国内镜像)".to_owned(), true),
            DownloadRouteMode::HfMirror => ("hf-mirror.com (国内镜像)".to_owned(), true),
            DownloadRouteMode::HuggingFace => ("HuggingFace (官方直连)".to_owned(), false),
        }
    }

    fn trigger_search_or_open(&mut self, cx: &mut Context<Self>) {
        let query = self.search_input.read(cx).text().trim().to_owned();
        if query.is_empty() {
            return;
        }
        if let Some((detected_src, repo_id)) = parse_direct_repo_input(&query) {
            if let Some(src) = detected_src {
                self.source = src;
            }
            self.search_results.clear();
            self.results_page = 0;
            self.open_repo(repo_id, self.source, cx);
            return;
        }
        if self.searching {
            return;
        }
        self.searching = true;
        self.results_page = 0;
        self.results_collapsed = false;
        self.notice = None;
        let sink = Arc::clone(&self.pending_search);
        let sort = self.search_sort;
        match self.search_scope {
            SearchScope::Combined => {
                spawn_search_combined(query, SEARCH_LIMIT, sort, move |res| {
                    *sink.lock() = Some(res.map_err(|err| err.to_string()));
                });
            }
            SearchScope::ModelScope => {
                spawn_search_models_sorted(
                    HubSource::ModelScope,
                    query,
                    SEARCH_LIMIT,
                    sort,
                    move |res| {
                        *sink.lock() = Some(res.map_err(|err| err.to_string()));
                    },
                );
            }
            SearchScope::HfMirror => {
                spawn_search_models_sorted(
                    HubSource::HfMirror,
                    query,
                    SEARCH_LIMIT,
                    sort,
                    move |res| {
                        *sink.lock() = Some(res.map_err(|err| err.to_string()));
                    },
                );
            }
            SearchScope::HuggingFace => {
                spawn_search_models_sorted(
                    HubSource::HuggingFace,
                    query,
                    SEARCH_LIMIT,
                    sort,
                    move |res| {
                        *sink.lock() = Some(res.map_err(|err| err.to_string()));
                    },
                );
            }
        }
        cx.notify();
    }

    fn open_repo(&mut self, repo_id: String, source: HubSource, cx: &mut Context<Self>) {
        self.source = source;
        self.selected_repo = Some(repo_id.clone());
        self.repo_files.clear();
        self.selected_files.clear();
        self.full_repo_mode = true;
        self.files_collapsed = false;
        self.readme_open = false;
        self.readme_loading = false;
        self.readme_content = None;
        self.download_sheet_open = false;
        self.loading_files = true;
        self.notice = None;
        let sink = Arc::clone(&self.pending_files);
        spawn_list_repo_files(source, repo_id, move |res| {
            *sink.lock() = Some(res.map_err(|err| err.to_string()));
        });
        cx.notify();
    }

    fn toggle_readme(&mut self, cx: &mut Context<Self>) {
        self.readme_open = !self.readme_open;
        if self.readme_open
            && self.readme_content.is_none()
            && !self.readme_loading
            && let Some(repo_id) = self.selected_repo.clone()
        {
            self.readme_loading = true;
            let sink = Arc::clone(&self.pending_readme);
            spawn_fetch_readme(self.source, repo_id, move |res| {
                *sink.lock() = Some(res.map_err(|err| err.to_string()));
            });
        }
        cx.notify();
    }

    fn toggle_file_selection(&mut self, filename: &str, cx: &mut Context<Self>) {
        if self.selected_files.contains(filename) {
            self.selected_files.remove(filename);
            self.full_repo_mode = false;
        } else {
            self.selected_files.insert(filename.to_owned());
            if !self.repo_files.is_empty() && self.selected_files.len() == self.repo_files.len() {
                self.full_repo_mode = true;
            }
        }
        cx.notify();
    }

    fn select_all_files(&mut self, cx: &mut Context<Self>) {
        self.selected_files = self.repo_files.iter().map(|f| f.filename.clone()).collect();
        self.full_repo_mode = true;
        cx.notify();
    }

    fn clear_file_selection(&mut self, cx: &mut Context<Self>) {
        self.selected_files.clear();
        self.full_repo_mode = false;
        cx.notify();
    }

    fn confirm_start_download(&mut self, cx: &mut Context<Self>) {
        if self.is_downloading() {
            return;
        }
        let Some(repo_id) = self.selected_repo.clone() else {
            return;
        };
        let chosen_hub_files: Vec<HubFile> = if self.full_repo_mode {
            self.repo_files.clone()
        } else {
            self.repo_files
                .iter()
                .filter(|f| self.selected_files.contains(&f.filename))
                .cloned()
                .collect()
        };
        if !self.full_repo_mode && chosen_hub_files.is_empty() {
            self.notice = Some(t!("hub.select_at_least_one").into_owned());
            cx.notify();
            return;
        }

        let base_dir = self.target_dir.lock().clone();
        let dest_dir = resolve_repo_local_dir(&base_dir, &repo_id);
        let _ = prepare_task_directory(&dest_dir, &repo_id);

        let (source_label, using_mirror) = self.source_summary();
        let expected_files: Vec<ExpectedFile> = chosen_hub_files
            .iter()
            .map(|f| ExpectedFile {
                filename: f.filename.clone(),
                size_bytes: f.size_bytes,
                expected_sha256: f.sha256.clone(),
                download_url: f.download_url.clone(),
            })
            .collect();

        let task_id = new_task_id();
        let runner_label = downloader_label(self.downloader_kind).to_owned();
        let task = DownloadTask {
            id: task_id,
            repo_id,
            source_label,
            using_mirror,
            downloader: self.downloader_kind,
            runner_label,
            local_dir: dest_dir,
            full_repo: self.full_repo_mode,
            files: expected_files,
            status: TaskStatus::Downloading,
            hash_state: HashVerifyState::Pending,
            hash_detail: None,
            error: None,
            created_unix_ms: now_unix_ms(),
            run: None,
        };
        self.store.upsert(task.clone());
        self.persist_store();
        self.download_sheet_open = false;
        self.dispatch_task(&task, cx);
    }

    fn resume_task(&mut self, task_id: &str, cx: &mut Context<Self>) {
        if self.is_downloading() {
            return;
        }
        let Some(mut task) = self.store.tasks.iter().find(|t| t.id == task_id).cloned() else {
            return;
        };
        log::info!(
            "hub resume requested: task={} previous_status={:?} downloader={:?} runner={} has_run={} existing_part_bytes={}",
            task.id,
            task.status,
            task.downloader,
            task.runner_label,
            task.run.is_some(),
            http_part_bytes_for_task(&task)
        );
        let _ = prepare_task_directory(&task.local_dir, &task.repo_id);
        task.status = TaskStatus::Downloading;
        task.error = None;
        self.store.upsert(task.clone());
        self.persist_store();
        self.dispatch_task(&task, cx);
    }

    #[expect(
        clippy::too_many_lines,
        reason = "dispatches built-in HTTP, detached CLI, or in-process fallback with logging"
    )]
    fn dispatch_task(&mut self, task: &DownloadTask, cx: &mut Context<Self>) {
        let single_hub_file = task.files.first().map(|f| HubFile {
            filename: f.filename.clone(),
            size_bytes: f.size_bytes,
            sha256: f.expected_sha256.clone(),
            download_url: f.download_url.clone(),
        });

        if task.downloader == DownloaderKind::BuiltinHttp {
            if let Some(file) = single_hub_file {
                self.launch_http_for_task(task.id.clone(), &file, cx);
            } else {
                self.update_task_status(
                    &task.id,
                    TaskStatus::Failed,
                    Some("内置 HTTP 仅支持明确文件列表".to_owned()),
                );
                cx.notify();
            }
            return;
        }

        let Some(report) = self.toolchain_report.lock().clone() else {
            if let Some(file) = single_hub_file {
                self.launch_http_for_task(task.id.clone(), &file, cx);
            } else {
                self.update_task_status(
                    &task.id,
                    TaskStatus::Failed,
                    Some(t!("toolchain.probing").into_owned()),
                );
                cx.notify();
            }
            return;
        };

        let include_files: Vec<String> = if task.full_repo {
            Vec::new()
        } else {
            task.files.iter().map(|f| f.filename.clone()).collect()
        };
        let pref = match task.downloader {
            DownloaderKind::HfdAria2c => PreferredDownloader::HfdAria2c,
            DownloaderKind::HfCli => PreferredDownloader::HfCli,
            DownloaderKind::ModelScopeCli => PreferredDownloader::ModelScopeCli,
            DownloaderKind::Auto | DownloaderKind::BuiltinHttp => PreferredDownloader::Auto,
        };
        let sources = self.effective_sources();
        let req = CliDownloadRequest {
            repo_id: task.repo_id.clone(),
            include_files,
            local_dir: task.local_dir.clone(),
            sources,
            preferred_downloader: pref,
        };
        if let Some(prepared) = prepare_detached_cli_download(
            &req,
            &report,
            &run_script_path(&task.local_dir),
            &run_exit_path(&task.local_dir),
        ) {
            match self.launch_detached_for_task(task, &prepared, cx) {
                Ok(()) => return,
                Err(err) => {
                    log::warn!(
                        "hub detached launch failed: task={} error={err} -> falling back to in-process CLI runner",
                        task.id
                    );
                    let _ = std::fs::remove_file(run_script_path(&task.local_dir));
                }
            }
        }

        // In-process fallback for machines without Git Bash or when detached spawn fails.
        log::info!(
            "hub dispatch: task={} downloader={:?} runner={} -> in-process CLI runner",
            task.id,
            task.downloader,
            task.runner_label
        );
        if let Some(record) = self.store.tasks.iter_mut().find(|t| t.id == task.id) {
            record.run = None;
        }
        self.persist_store();
        let cancel = Arc::new(AtomicBool::new(false));

        self.active_cli = Some(ActiveCliRun {
            task_id: task.id.clone(),
            running: true,
            pausing: false,
            logs: Vec::new(),
            cancel: Arc::clone(&cancel),
            fallback_file: if task.files.len() == 1 {
                single_hub_file
            } else {
                None
            },
        });

        let logs_sink = Arc::clone(&self.pending_cli_logs);
        let res_sink = Arc::clone(&self.pending_cli_result);
        let tid = task.id.clone();
        basalt_platform::spawn_thread("basalt-cli-model-dl", move || {
            let mut on_log = |line: String| {
                logs_sink.lock().push(line);
            };
            let res = run_priority_cli_download(&req, &report, &cancel, &mut on_log);
            *res_sink.lock() = Some((tid, res));
        });
        cx.notify();
    }

    /// Launches a detached multi-source CLI wrapper and records its process identity.
    fn launch_detached_for_task(
        &mut self,
        task: &DownloadTask,
        prepared: &DetachedCliDownload,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        std::fs::create_dir_all(run_dir(&task.local_dir))
            .map_err(|error| format!("failed to create run directory: {error}"))?;
        let script_path = run_script_path(&task.local_dir);
        let log_path = run_log_path(&task.local_dir);
        let exit_path = run_exit_path(&task.local_dir);
        // A resume starts from a clean exit marker/wrapper while keeping partial data; any
        // previous run's Job Object must be terminated before reusing the destination.
        if let Some(old_job) = self
            .store
            .tasks
            .iter()
            .find(|record| record.id == task.id)
            .and_then(|record| record.run.as_ref())
            .map(|run| run.job_name.clone())
            && !old_job.is_empty()
        {
            let _ = terminate_job(&old_job);
        }
        cleanup_run_artifacts(&task.local_dir);
        std::fs::write(&script_path, prepared.script_body.as_bytes())
            .map_err(|error| format!("failed to write download script: {error}"))?;
        let started_unix_ms = now_unix_ms();
        let job_name = run_job_name(&task.id, started_unix_ms);
        let pid = spawn_detached_command(
            &prepared.program,
            &prepared.args,
            None,
            &log_path,
            &job_name,
        )
        .map_err(|error| format!("failed to spawn detached download: {error}"))?;
        let run = DetachedRun {
            pid,
            job_name,
            process_created_unix_ms: process_creation_unix_ms(pid).unwrap_or(0),
            log_file: log_path,
            exit_file: exit_path,
            started_unix_ms,
        };
        log::info!(
            "hub detached launch: task={} downloader={:?} runner={} pid={} created_ms={} job={} script={} log={} exit={}",
            task.id,
            task.downloader,
            prepared.runner_label,
            run.pid,
            run.process_created_unix_ms,
            run.job_name,
            script_path.display(),
            run.log_file.display(),
            run.exit_file.display()
        );
        if let Some(record) = self.store.tasks.iter_mut().find(|t| t.id == task.id) {
            record.run = Some(run);
            record.runner_label.clone_from(&prepared.runner_label);
            record.status = TaskStatus::Downloading;
            record.error = None;
        }
        self.persist_store();
        self.active_cli = Some(ActiveCliRun {
            task_id: task.id.clone(),
            running: true,
            pausing: false,
            logs: Vec::new(),
            cancel: Arc::new(AtomicBool::new(false)),
            fallback_file: None,
        });
        cx.notify();
        Ok(())
    }

    /// Switches a failed single-file CLI task to the built-in resumable HTTP downloader.
    ///
    /// Persists `BuiltinHttp` plus `run = None` before launching so a desktop restart pauses the
    /// task and a manual resume continues from the retained `.part` file instead of retrying CLI.
    fn switch_task_to_http_fallback(
        &mut self,
        task: &DownloadTask,
        trigger: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(expected) = task.files.first() else {
            log::warn!(
                "hub http fallback skipped: task={} trigger={} reason=no-expected-files",
                task.id,
                trigger
            );
            return false;
        };
        if task.files.len() != 1 {
            log::info!(
                "hub http fallback skipped: task={} trigger={} files={} reason=multi-file-not-supported-by-http",
                task.id,
                trigger,
                task.files.len()
            );
            return false;
        }
        if self
            .active_http
            .as_ref()
            .is_some_and(|active| active.task_id == task.id)
        {
            log::debug!(
                "hub http fallback skipped: task={} trigger={} reason=http-already-active",
                task.id,
                trigger
            );
            return false;
        }
        let file = HubFile {
            filename: expected.filename.clone(),
            size_bytes: expected.size_bytes,
            sha256: expected.expected_sha256.clone(),
            download_url: expected.download_url.clone(),
        };
        if self
            .active_cli
            .as_ref()
            .is_some_and(|cli| cli.task_id == task.id)
        {
            self.active_cli = None;
        }
        cleanup_run_artifacts(&task.local_dir);
        let removed = cleanup_cli_partials_for_http(task);
        let existing_part_bytes = http_part_bytes_for_task(task);
        let Some(record) = self
            .store
            .tasks
            .iter_mut()
            .find(|record| record.id == task.id)
        else {
            log::warn!(
                "hub http fallback skipped: task={} trigger={} reason=store-record-missing",
                task.id,
                trigger
            );
            return false;
        };
        let old_downloader = record.downloader;
        let old_runner = record.runner_label.clone();
        let old_run = record.run.clone();
        let new_runner = downloader_label(DownloaderKind::BuiltinHttp).to_owned();
        if !apply_http_fallback_state(record) {
            log::warn!(
                "hub http fallback skipped: task={} trigger={} reason=apply-state-rejected",
                task.id,
                trigger
            );
            return false;
        }
        record.runner_label.clone_from(&new_runner);
        log::info!(
            "hub http fallback: task={} trigger={} old_downloader={:?} old_runner={} old_pid={:?} old_job={:?} removed_cli_artifacts={:?} existing_part_bytes={} new_downloader=BuiltinHttp new_runner={}",
            task.id,
            trigger,
            old_downloader,
            old_runner,
            old_run.as_ref().map(|run| run.pid),
            old_run.as_ref().map(|run| run.job_name.as_str()),
            removed,
            existing_part_bytes,
            new_runner
        );
        self.persist_store();
        self.notice = Some(t!("hub.cli_fallback_http").into_owned());
        self.launch_http_for_task(task.id.clone(), &file, cx);
        true
    }

    fn launch_http_for_task(&mut self, task_id: String, file: &HubFile, cx: &mut Context<Self>) {
        let Some(local_dir) = self
            .store
            .tasks
            .iter()
            .find(|t| t.id == task_id)
            .map(|t| t.local_dir.clone())
        else {
            return;
        };
        let file_leaf = file
            .filename
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(&file.filename);
        let dest = local_dir.join(sanitize_segment(file_leaf));
        let existing_part_bytes = {
            let mut part = dest.as_os_str().to_os_string();
            part.push(".part");
            std::fs::metadata(&part).map_or(0, |meta| meta.len())
        };
        log::info!(
            "hub http launch: task={} filename={} dest={} existing_part_bytes={} url={}",
            task_id,
            file_leaf,
            dest.display(),
            existing_part_bytes,
            redact_url_for_log(&file.download_url)
        );
        let cancel = Arc::new(AtomicBool::new(false));
        let sink = Arc::clone(&self.pending_progress);

        self.active_http = Some(ActiveHttpRun {
            task_id,
            filename: file_leaf.to_owned(),
            progress: DownloadProgress {
                downloaded_bytes: 0,
                total_bytes: file.size_bytes,
                stage: DownloadStage::Downloading,
                error: None,
            },
            cancel: Arc::clone(&cancel),
            pausing: false,
            notified_verify: false,
        });

        spawn_download_file(
            file.download_url.clone(),
            dest,
            file.sha256.clone(),
            cancel,
            move |progress| {
                *sink.lock() = Some(progress);
            },
        );
        cx.notify();
    }

    /// Stops a detached CLI run (whole process tree) and persists the requested status.
    ///
    /// Returns `false` when the task has no detached run record, so callers keep the legacy
    /// cooperative cancel path for in-process HTTP/CLI transfers.
    fn stop_detached_run(&mut self, task_id: &str, status: TaskStatus) -> bool {
        let Some(run) = self
            .store
            .tasks
            .iter()
            .find(|task| task.id == task_id)
            .and_then(|task| task.run.clone())
        else {
            return false;
        };
        // The named job kills the whole tree, including MSYS descendants that reparented away
        // from the wrapper PID; fall back to taskkill for legacy records without a job name.
        let job_terminated = terminate_job(&run.job_name);
        let tree_fallback_killed =
            if !job_terminated && process_is_same(run.pid, run.process_created_unix_ms) {
                terminate_process_tree(run.pid)
            } else {
                false
            };
        log::info!(
            "hub detached stop: task={} requested_status={:?} pid={} job={} job_terminated={} tree_fallback_killed={}",
            task_id,
            status,
            run.pid,
            run.job_name,
            job_terminated,
            tree_fallback_killed
        );
        if let Some(task) = self.store.tasks.iter_mut().find(|task| task.id == task_id) {
            task.status = status;
            task.error = None;
        }
        if self
            .active_cli
            .as_ref()
            .is_some_and(|cli| cli.task_id == task_id)
        {
            self.active_cli = None;
        }
        self.persist_store();
        true
    }

    fn pause_active(&mut self, task_id: &str, cx: &mut Context<Self>) {
        if self.stop_detached_run(task_id, TaskStatus::Paused) {
            cx.notify();
            return;
        }
        if let Some(cli) = self.active_cli.as_mut()
            && cli.task_id == task_id
        {
            cli.pausing = true;
            cli.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(http) = self.active_http.as_mut()
            && http.task_id == task_id
        {
            http.pausing = true;
            http.cancel.store(true, Ordering::Relaxed);
        }
        cx.notify();
    }

    fn cancel_active(&mut self, task_id: &str, cx: &mut Context<Self>) {
        if self.stop_detached_run(task_id, TaskStatus::Cancelled) {
            cx.notify();
            return;
        }
        if let Some(cli) = self.active_cli.as_mut()
            && cli.task_id == task_id
        {
            cli.pausing = false;
            cli.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(http) = self.active_http.as_mut()
            && http.task_id == task_id
        {
            http.pausing = false;
            http.cancel.store(true, Ordering::Relaxed);
        }
        cx.notify();
    }

    fn check_external_for_task(&mut self, task_id: &str, cx: &mut Context<Self>) {
        let Some(task) = self.store.tasks.iter().find(|t| t.id == task_id) else {
            return;
        };
        // Require the sidecar-aware readiness check: simply finding a .basalt file is not enough
        // because aria2c writes sparse files at final size with a .aria2 control companion.
        if detect_external_files_ready(task) {
            self.notice = Some(t!("hub.external_detected_verifying").into_owned());
            self.start_hash_verification(task_id, cx);
        } else {
            self.notice = Some(t!("hub.external_not_ready").into_owned());
            cx.notify();
        }
    }

    fn confirm_delete_task(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.delete_confirm_id.take() {
            let del_files = self.delete_confirm_files;
            self.delete_confirm_files = false;
            let _ = self.store.remove(&id, del_files);
            self.persist_store();
        }
        cx.notify();
    }

    fn is_downloading(&self) -> bool {
        let http_busy = self.active_http.as_ref().is_some_and(|active| {
            matches!(
                active.progress.stage,
                DownloadStage::Downloading | DownloadStage::Verifying
            )
        });
        let cli_busy = self.active_cli.as_ref().is_some_and(|cli| cli.running);
        // A persisted Downloading task whose detached run has not been adopted yet still owns
        // the single active download slot.
        let persisted_busy = self
            .store
            .tasks
            .iter()
            .any(|task| task.status == TaskStatus::Downloading);
        http_busy || cli_busy || persisted_busy
    }

    #[expect(
        clippy::too_many_lines,
        reason = "renders persistent download manager task cards, logs, actions, and delete confirmation"
    )]
    fn render_download_manager(&self, cx: &mut Context<Self>) -> Option<Card> {
        if self.store.tasks.is_empty() {
            return None;
        }
        let mut card = Card::new().heading(format!(
            "{} ({})",
            t!("hub.manager_title"),
            self.store.tasks.len()
        ));

        for (idx, task) in self.store.tasks.iter().enumerate() {
            let tid = task.id.clone();
            let tid_pause = tid.clone();
            let tid_resume = tid.clone();
            let tid_cancel = tid.clone();
            let tid_check = tid.clone();
            let reveal_dir = task.local_dir.clone();
            let urls_to_copy: String = task
                .files
                .iter()
                .map(|f| f.download_url.as_str())
                .collect::<Vec<_>>()
                .join("\n");

            let (status_text, status_color) = match task.status {
                TaskStatus::Queued => (t!("hub.status_queued").into_owned(), theme::text_muted()),
                TaskStatus::Downloading => {
                    let label = if task.run.is_some() {
                        t!("hub.stage_downloading_bg")
                    } else {
                        t!("hub.stage_downloading")
                    };
                    (label.into_owned(), theme::signal())
                }
                TaskStatus::Paused => (t!("hub.status_paused").into_owned(), theme::text_muted()),
                TaskStatus::Verifying => (t!("hub.stage_verifying").into_owned(), theme::signal()),
                TaskStatus::Completed => (t!("hub.stage_completed").into_owned(), theme::synced()),
                TaskStatus::HashMismatch => {
                    (t!("hub.status_hash_mismatch").into_owned(), theme::danger())
                }
                TaskStatus::Failed => (t!("hub.stage_failed").into_owned(), theme::danger()),
                TaskStatus::Cancelled => {
                    (t!("hub.stage_cancelled").into_owned(), theme::text_muted())
                }
            };

            let is_active_now = task.status == TaskStatus::Downloading;
            let can_resume = matches!(
                task.status,
                TaskStatus::Paused
                    | TaskStatus::Failed
                    | TaskStatus::Cancelled
                    | TaskStatus::HashMismatch
            ) && !self.is_downloading();

            let mut actions = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(theme::s_4());
            if is_active_now {
                actions = actions
                    .child(
                        Button::new(format!("btn-dlm-pause-{idx}"), t!("hub.pause_action"))
                            .variant(ButtonVariant::Standard)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(move |this, _ev, _w, cx| {
                                this.pause_active(&tid_pause, cx);
                            })),
                    )
                    .child(
                        Button::new(format!("btn-dlm-cancel-{idx}"), t!("hub.cancel_action"))
                            .variant(ButtonVariant::Danger)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(move |this, _ev, _w, cx| {
                                this.cancel_active(&tid_cancel, cx);
                            })),
                    );
            } else if can_resume {
                actions = actions.child(
                    Button::new(format!("btn-dlm-resume-{idx}"), t!("hub.resume_action"))
                        .variant(ButtonVariant::Primary)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(move |this, _ev, _w, cx| {
                            this.resume_task(&tid_resume, cx);
                        })),
                );
            }

            if !urls_to_copy.is_empty() {
                actions = actions.child(
                    Button::new(format!("btn-dlm-copy-{idx}"), t!("hub.copy_url_action"))
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(move |this, _ev, _w, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(urls_to_copy.clone()));
                            this.notice = Some(t!("hub.copied_url_notice").into_owned());
                            cx.notify();
                        })),
                );
            }

            actions = actions.child(
                Button::new(format!("btn-dlm-open-{idx}"), t!("hub.open_dir_action"))
                    .variant(ButtonVariant::Standard)
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(move |_this, _ev, _w, _cx| {
                        reveal_in_file_manager(reveal_dir.clone());
                    })),
            );

            if task.status != TaskStatus::Completed && !is_active_now {
                actions = actions.child(
                    Button::new(
                        format!("btn-dlm-check-{idx}"),
                        t!("hub.check_external_action"),
                    )
                    .variant(ButtonVariant::Standard)
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(move |this, _ev, _w, cx| {
                        this.check_external_for_task(&tid_check, cx);
                    })),
                );
            }

            if !is_active_now {
                actions = actions.child(
                    Button::new(format!("btn-dlm-del-{idx}"), t!("hub.delete_record_action"))
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(move |this, _ev, _w, cx| {
                            this.delete_confirm_id = Some(tid.clone());
                            this.delete_confirm_files = false;
                            cx.notify();
                        })),
                );
            }

            let mirror_tag = if task.using_mirror {
                t!("hub.using_mirror_badge")
            } else {
                t!("hub.using_official_badge")
            };
            let meta_line = format!(
                "{} [{}]  ·  {}  ·  {}",
                task.source_label,
                mirror_tag,
                task.runner_label,
                task.local_dir.display()
            );

            let mut item_box = div()
                .flex()
                .flex_col()
                .gap(theme::s_6())
                .p(theme::s_8())
                .bg(theme::wash())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_8())
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(theme::s_8())
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(theme::s_8())
                                .child(theme::type_mono(div()).child(task.repo_id.clone()))
                                .child(
                                    theme::type_caption(div())
                                        .text_color(status_color)
                                        .child(status_text),
                                ),
                        )
                        .child(actions),
                )
                .child(
                    theme::type_caption(div())
                        .text_color(theme::text_muted())
                        .child(meta_line),
                );

            if let Some(error) = &task.error
                && task.hash_state != HashVerifyState::Mismatch
            {
                item_box = item_box.child(
                    theme::type_caption(div())
                        .text_color(theme::danger())
                        .child(error.clone()),
                );
            }

            if let Some(detail) = &task.hash_detail {
                let hash_color = match task.hash_state {
                    HashVerifyState::Verified => theme::synced(),
                    HashVerifyState::Mismatch => theme::danger(),
                    _ => theme::text_muted(),
                };
                item_box = item_box.child(
                    theme::type_caption(div())
                        .text_color(hash_color)
                        .child(format!("SHA-256: {detail}")),
                );
            }

            if let Some(http) = &self.active_http
                && http.task_id == task.id
            {
                let dl_mib = http.progress.downloaded_bytes as f64 / MIB;
                let progress_line =
                    if let Some(total) = http.progress.total_bytes.filter(|&t| t > 0) {
                        let pct = (http.progress.downloaded_bytes as f64 / total as f64 * 100.0)
                            .min(100.0);
                        format!(
                            "{}: {dl_mib:.1} / {:.1} MiB ({pct:.0}%)",
                            http.filename,
                            total as f64 / MIB
                        )
                    } else {
                        format!("{}: {dl_mib:.1} MiB", http.filename)
                    };
                item_box = item_box.child(theme::type_mono(div()).child(progress_line));
            }

            if let Some(cli) = &self.active_cli
                && cli.task_id == task.id
                && !cli.logs.is_empty()
            {
                let start = cli.logs.len().saturating_sub(6);
                let mut log_box = div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_2())
                    .p(theme::s_6())
                    .bg(theme::card())
                    .border(theme::border_1())
                    .border_color(theme::line())
                    .rounded(theme::r_6());
                for line in &cli.logs[start..] {
                    log_box = log_box.child(
                        theme::type_mono(div())
                            .text_size(theme::fs_11())
                            .child(line.clone()),
                    );
                }
                item_box = item_box.child(log_box);
            }

            if self.delete_confirm_id.as_deref() == Some(task.id.as_str()) {
                let checked = self.delete_confirm_files;
                item_box = item_box.child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(theme::s_8())
                        .p(theme::s_8())
                        .bg(theme::card())
                        .border(theme::border_1())
                        .border_color(theme::danger())
                        .rounded(theme::r_6())
                        .child(
                            div()
                                .id(format!("dlm-del-check-{idx}"))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(theme::s_6())
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _ev, _w, cx| {
                                    this.delete_confirm_files = !this.delete_confirm_files;
                                    cx.notify();
                                }))
                                .child(theme::type_mono(div()).child(if checked {
                                    "☑"
                                } else {
                                    "☐"
                                }))
                                .child(
                                    theme::type_detail(div())
                                        .child(t!("hub.delete_also_files").into_owned()),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(theme::s_6())
                                .child(
                                    Button::new(
                                        format!("btn-dlm-del-ok-{idx}"),
                                        t!("hub.delete_confirm_action"),
                                    )
                                    .variant(ButtonVariant::Danger)
                                    .size(ButtonSize::Small)
                                    .on_click(cx.listener(
                                        |this, _ev, _w, cx| {
                                            this.confirm_delete_task(cx);
                                        },
                                    )),
                                )
                                .child(
                                    Button::new(
                                        format!("btn-dlm-del-cancel-{idx}"),
                                        t!("hub.cancel_action"),
                                    )
                                    .variant(ButtonVariant::Standard)
                                    .size(ButtonSize::Small)
                                    .on_click(cx.listener(
                                        |this, _ev, _w, cx| {
                                            this.delete_confirm_id = None;
                                            this.delete_confirm_files = false;
                                            cx.notify();
                                        },
                                    )),
                                ),
                        ),
                );
            }

            card = card.child(item_box);
        }

        Some(card)
    }
}

impl Render for HubPane {
    #[expect(
        clippy::too_many_lines,
        reason = "composes download dir reminder, unified search, file picker, route/downloader sheet, and download manager"
    )]
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let scopes = [
            (SearchScope::Combined, t!("hub.scope_combined").into_owned()),
            (SearchScope::ModelScope, "ModelScope".to_owned()),
            (SearchScope::HfMirror, "HF Mirror".to_owned()),
            (SearchScope::HuggingFace, "Hugging Face".to_owned()),
        ];
        let source_seg = segmented_track().children(scopes.into_iter().map(|(scope, label)| {
            SegmentOption::new(
                format!("hub-scope-{scope:?}"),
                label,
                self.search_scope == scope,
            )
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.search_scope = scope;
                match scope {
                    SearchScope::ModelScope => this.source = HubSource::ModelScope,
                    SearchScope::HfMirror => this.source = HubSource::HfMirror,
                    SearchScope::HuggingFace => this.source = HubSource::HuggingFace,
                    SearchScope::Combined => {}
                }
                cx.notify();
            }))
        }));

        let sorts = [
            (HubSort::Trending, t!("hub.sort_trending").into_owned()),
            (HubSort::Downloads, t!("hub.sort_downloads").into_owned()),
            (HubSort::Likes, t!("hub.sort_likes").into_owned()),
            (HubSort::Modified, t!("hub.sort_modified").into_owned()),
        ];
        let sort_seg = segmented_track().children(sorts.into_iter().map(|(sort, label)| {
            SegmentOption::new(
                format!("hub-sort-{sort:?}"),
                label,
                self.search_sort == sort,
            )
            .on_click(cx.listener(move |this, _event, _window, cx| {
                if this.search_sort != sort {
                    this.search_sort = sort;
                    this.results_page = 0;
                    if !this.search_results.is_empty() && !this.searching {
                        this.trigger_search_or_open(cx);
                    } else {
                        cx.notify();
                    }
                }
            }))
        }));

        let search_card = Card::new()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(theme::s_8())
                    .child(source_seg)
                    .child(sort_seg),
            )
            .child(
                theme::type_caption(div())
                    .text_color(theme::text_muted())
                    .child(t!("hub.unified_search_hint").into_owned()),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .gap(theme::s_8())
                    .child(div().flex_1().min_w_0().child(self.search_input.clone()))
                    .child(
                        div().flex_shrink_0().child(
                            Button::new(
                                "btn-hub-search",
                                if self.searching {
                                    t!("hub.searching").into_owned()
                                } else {
                                    t!("hub.search_or_open_action").into_owned()
                                },
                            )
                            .variant(ButtonVariant::Primary)
                            .size(ButtonSize::Small)
                            .disabled(self.searching)
                            .on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    this.trigger_search_or_open(cx);
                                },
                            )),
                        ),
                    ),
            );

        let mut root = div().flex().flex_col().gap(theme::s_12()).w_full();

        if !self.download_dir_configured.load(Ordering::Relaxed) {
            root = root.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(theme::s_8())
                    .px(theme::s_12())
                    .py(theme::s_8())
                    .bg(theme::card())
                    .border(theme::border_1())
                    .border_color(theme::signal_line())
                    .rounded(theme::r_8())
                    .child(
                        theme::type_detail(div())
                            .child(t!("hub.configure_dir_reminder").into_owned()),
                    )
                    .child(
                        Button::new("btn-hub-goto-settings", t!("updater.goto_settings_install"))
                            .variant(ButtonVariant::Primary)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(|this, _ev, _w, cx| {
                                this.open_settings_requested.store(true, Ordering::Relaxed);
                                cx.notify();
                            })),
                    ),
            );
        }

        root = root.child(search_card);

        if let Some(msg) = &self.notice {
            root = root.child(Card::new().child(theme::type_detail(div()).child(msg.clone())));
        }

        if let Some(manager_card) = self.render_download_manager(cx) {
            root = root.child(manager_card);
        }

        if self.search_results.is_empty() && self.selected_repo.is_none() && !self.searching {
            root = root.child(
                Card::new()
                    .child(theme::type_dense(div()).child(t!("hub.empty_hint").into_owned())),
            );
        } else if !self.search_results.is_empty() {
            let total = self.search_results.len();
            let total_pages = total.div_ceil(RESULTS_PER_PAGE).max(1);
            let page = self.results_page.min(total_pages - 1);
            let start = page * RESULTS_PER_PAGE;
            let end = (start + RESULTS_PER_PAGE).min(total);

            let mut results_header = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(theme::s_8())
                .w_full()
                .child(
                    div()
                        .id("btn-hub-toggle-results")
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(theme::s_6())
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _ev, _w, cx| {
                            this.results_collapsed = !this.results_collapsed;
                            cx.notify();
                        }))
                        .child(
                            theme::type_mono(div())
                                .text_color(theme::text_muted())
                                .child(if self.results_collapsed { "▸" } else { "▾" }),
                        )
                        .child(
                            theme::type_card_heading(div())
                                .child(format!("{} ({total})", t!("hub.results_title"))),
                        ),
                );

            if !self.results_collapsed && total_pages > 1 {
                results_header = results_header.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(theme::s_6())
                        .child(
                            Button::new("btn-hub-page-prev", t!("hub.page_prev").into_owned())
                                .variant(ButtonVariant::Standard)
                                .size(ButtonSize::Small)
                                .disabled(page == 0)
                                .on_click(cx.listener(|this, _ev, _w, cx| {
                                    this.results_page = this.results_page.saturating_sub(1);
                                    cx.notify();
                                })),
                        )
                        .child(
                            theme::type_mono(div())
                                .text_color(theme::text_muted())
                                .child(format!("{} / {total_pages}", page + 1)),
                        )
                        .child(
                            Button::new("btn-hub-page-next", t!("hub.page_next").into_owned())
                                .variant(ButtonVariant::Standard)
                                .size(ButtonSize::Small)
                                .disabled(page + 1 >= total_pages)
                                .on_click(cx.listener(move |this, _ev, _w, cx| {
                                    if this.results_page + 1 < total_pages {
                                        this.results_page += 1;
                                        cx.notify();
                                    }
                                })),
                        ),
                );
            }

            let mut results_card = Card::new().child(results_header);
            if !self.results_collapsed {
                for (offset, model) in self.search_results[start..end].iter().enumerate() {
                    let idx = start + offset;
                    let repo_id = model.repo_id.clone();
                    let model_src = model.source;
                    let web_url = model.web_url();
                    let selected = self.selected_repo.as_deref() == Some(model.repo_id.as_str());
                    let date_part = model
                        .last_modified
                        .as_deref()
                        .and_then(|s| s.get(..10))
                        .map_or_default(|d| format!("  ·  {d}"));
                    let meta = format!(
                        "{}  ·  ↓{}  ♥{}{date_part}",
                        model.source.label(),
                        model.downloads,
                        model.likes
                    );
                    results_card = results_card.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(theme::s_8())
                            .w_full()
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .child(theme::type_detail(div()).child(model.repo_id.clone()))
                                    .child(theme::type_caption(div()).child(meta)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(theme::s_6())
                                    .flex_shrink_0()
                                    .child(
                                        Button::new(
                                            format!("btn-hub-web-{idx}"),
                                            t!("hub.open_web_action").into_owned(),
                                        )
                                        .variant(ButtonVariant::Standard)
                                        .size(ButtonSize::Small)
                                        .on_click(
                                            cx.listener(move |_this, _ev, _w, _cx| {
                                                open_url_in_browser(&web_url);
                                            }),
                                        ),
                                    )
                                    .child(
                                        Button::new(
                                            format!("btn-hub-open-{idx}"),
                                            t!("hub.files_action").into_owned(),
                                        )
                                        .variant(if selected {
                                            ButtonVariant::Primary
                                        } else {
                                            ButtonVariant::Standard
                                        })
                                        .size(ButtonSize::Small)
                                        .on_click(
                                            cx.listener(move |this, _event, _window, cx| {
                                                this.source = model_src;
                                                this.files_collapsed = false;
                                                this.open_repo(repo_id.clone(), model_src, cx);
                                            }),
                                        ),
                                    ),
                            ),
                    );
                }
            }
            root = root.child(results_card);
        }

        if let Some(repo) = &self.selected_repo {
            let busy = self.is_downloading();
            let dl_btn_label = if self.full_repo_mode {
                t!("hub.download_full_repo").into_owned()
            } else {
                format!(
                    "{} ({})",
                    t!("hub.download_selected_files"),
                    self.selected_files.len()
                )
            };

            let repo_web = repo_web_url(self.source, repo);
            let repo_header = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(theme::s_8())
                .w_full()
                .child(
                    div()
                        .id("btn-hub-toggle-files")
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(theme::s_6())
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _ev, _w, cx| {
                            this.files_collapsed = !this.files_collapsed;
                            cx.notify();
                        }))
                        .child(
                            theme::type_mono(div())
                                .text_color(theme::text_muted())
                                .child(if self.files_collapsed { "▸" } else { "▾" }),
                        )
                        .child(
                            theme::type_card_heading(div())
                                .child(format!("{repo} — {}", t!("hub.files_title"))),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(theme::s_6())
                        .child(
                            Button::new("btn-hub-repo-web", t!("hub.open_web_action").into_owned())
                                .variant(ButtonVariant::Standard)
                                .size(ButtonSize::Small)
                                .on_click(cx.listener(move |_this, _ev, _w, _cx| {
                                    open_url_in_browser(&repo_web);
                                })),
                        )
                        .child(
                            Button::new(
                                "btn-hub-toggle-readme",
                                if self.readme_open {
                                    format!("{} ▾", t!("hub.view_readme"))
                                } else {
                                    format!("{} ▸", t!("hub.view_readme"))
                                },
                            )
                            .variant(if self.readme_open {
                                ButtonVariant::Primary
                            } else {
                                ButtonVariant::Standard
                            })
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                |this, _ev, _w, cx| {
                                    this.files_collapsed = false;
                                    this.toggle_readme(cx);
                                },
                            )),
                        )
                        .child(
                            Button::new("btn-hub-open-dl-sheet", dl_btn_label)
                                .variant(ButtonVariant::Primary)
                                .size(ButtonSize::Small)
                                .disabled(busy)
                                .on_click(cx.listener(|this, _ev, _w, cx| {
                                    this.files_collapsed = false;
                                    this.download_sheet_open = !this.download_sheet_open;
                                    cx.notify();
                                })),
                        ),
                );

            let mut files_card = Card::new().child(repo_header);

            if !self.files_collapsed {
                if self.download_sheet_open {
                    let route_modes = [
                        (
                            DownloadRouteMode::PriorityAuto,
                            t!("hub.route_priority_auto").into_owned(),
                        ),
                        (DownloadRouteMode::ModelScope, "ModelScope".to_owned()),
                        (DownloadRouteMode::HfMirror, "hf-mirror (镜像)".to_owned()),
                        (
                            DownloadRouteMode::HuggingFace,
                            "HuggingFace (官方)".to_owned(),
                        ),
                    ];
                    let route_seg =
                        segmented_track().children(route_modes.into_iter().map(|(mode, label)| {
                            SegmentOption::new(
                                format!("hub-route-{mode:?}"),
                                label,
                                self.route_mode == mode,
                            )
                            .on_click(cx.listener(
                                move |this, _ev, _w, cx| {
                                    this.route_mode = mode;
                                    cx.notify();
                                },
                            ))
                        }));

                    let dl_choices = [
                        (DownloaderKind::Auto, t!("hub.dl_auto").into_owned()),
                        (DownloaderKind::HfdAria2c, "hfd + aria2c".to_owned()),
                        (DownloaderKind::HfCli, "hf CLI".to_owned()),
                        (DownloaderKind::ModelScopeCli, "modelscope".to_owned()),
                        (
                            DownloaderKind::BuiltinHttp,
                            t!("hub.dl_builtin_http").into_owned(),
                        ),
                    ];
                    let dl_seg =
                        segmented_track().children(dl_choices.into_iter().map(|(kind, label)| {
                            SegmentOption::new(
                                format!("hub-dlk-{kind:?}"),
                                label,
                                self.downloader_kind == kind,
                            )
                            .on_click(cx.listener(
                                move |this, _ev, _w, cx| {
                                    this.downloader_kind = kind;
                                    cx.notify();
                                },
                            ))
                        }));

                    let dest_preview = resolve_repo_local_dir(&self.target_dir.lock(), repo)
                        .display()
                        .to_string();
                    let (source_summary, _) = self.source_summary();
                    let plan_preview = self.toolchain_report.lock().as_ref().map(|report| {
                        let parts: Vec<String> = self
                            .effective_sources()
                            .into_iter()
                            .filter(|s| s.enabled)
                            .map(|s| {
                                let plan = plan_model_download(s.source, report);
                                let tag = match s.source {
                                    DownloadSourceKind::ModelScope => "ModelScope",
                                    DownloadSourceKind::HfMirror => "hf-mirror",
                                    DownloadSourceKind::HuggingFace => "HF",
                                };
                                format!("{tag}({})", plan.runner)
                            })
                            .collect();
                        if parts.is_empty() {
                            t!("hub.no_source_enabled").into_owned()
                        } else {
                            parts.join(" → ")
                        }
                    });

                    files_card = files_card.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme::s_8())
                            .p(theme::s_12())
                            .bg(theme::wash())
                            .border(theme::border_1())
                            .border_color(theme::signal_line())
                            .rounded(theme::r_8())
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .justify_between()
                                    .gap(theme::s_8())
                                    .child(route_seg)
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(theme::s_6())
                                            .child(
                                                Button::new(
                                                    "btn-hub-confirm-dl",
                                                    t!("hub.confirm_download_action").into_owned(),
                                                )
                                                .variant(ButtonVariant::Primary)
                                                .size(ButtonSize::Small)
                                                .disabled(busy)
                                                .on_click(cx.listener(|this, _ev, _w, cx| {
                                                    this.confirm_start_download(cx);
                                                })),
                                            )
                                            .child(
                                                Button::new(
                                                    "btn-hub-close-dl-sheet",
                                                    t!("hub.cancel_action").into_owned(),
                                                )
                                                .variant(ButtonVariant::Standard)
                                                .size(ButtonSize::Small)
                                                .on_click(cx.listener(|this, _ev, _w, cx| {
                                                    this.download_sheet_open = false;
                                                    cx.notify();
                                                })),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(theme::s_8())
                                    .child(
                                        theme::type_caption(div())
                                            .text_color(theme::text_muted())
                                            .child(t!("hub.downloader_label").into_owned()),
                                    )
                                    .child(dl_seg),
                            )
                            .child(
                                theme::type_caption(div())
                                    .text_color(theme::text_muted())
                                    .child(format!(
                                        "{source_summary}  ·  --local-dir \"{dest_preview}\""
                                    )),
                            )
                            .child(
                                theme::type_caption(div())
                                    .text_color(theme::text_muted())
                                    .child(
                                        plan_preview.unwrap_or_else(|| {
                                            t!("toolchain.probing").into_owned()
                                        }),
                                    ),
                            )
                            .child(
                                theme::type_caption(div())
                                    .text_color(theme::signal())
                                    .child(t!("hub.resume_capability_hint").into_owned()),
                            ),
                    );
                }

                if self.readme_open {
                    let readme_body: Vec<String> = if self.readme_loading {
                        vec![t!("hub.loading_readme").into_owned()]
                    } else {
                        match &self.readme_content {
                            Some(Ok(text)) => {
                                text.lines().take(120).map(ToOwned::to_owned).collect()
                            }
                            Some(Err(err)) => vec![err.clone()],
                            None => Vec::new(),
                        }
                    };
                    files_card = files_card.child(
                        div()
                            .id("hub-readme-scroll")
                            .w_full()
                            .h(theme::metric_tile_h() * 2.2)
                            .overflow_y_scroll()
                            .track_scroll(&self.readme_scroll)
                            .p(theme::s_8())
                            .bg(theme::wash())
                            .border(theme::border_1())
                            .border_color(theme::line())
                            .rounded(theme::r_8())
                            .child(div().flex().flex_col().gap(theme::s_2()).children(
                                readme_body.into_iter().map(|line| {
                                    theme::type_mono(div())
                                        .text_size(theme::fs_11())
                                        .child(if line.is_empty() {
                                            " ".to_owned()
                                        } else {
                                            line
                                        })
                                        .into_any_element()
                                }),
                            )),
                    );
                }

                if self.loading_files {
                    files_card = files_card.child(
                        theme::type_dense(div()).child(t!("hub.loading_files").into_owned()),
                    );
                } else if self.repo_files.is_empty() {
                    files_card = files_card.child(
                        theme::type_dense(div()).child(t!("hub.no_files_hint").into_owned()),
                    );
                } else {
                    files_card = files_card.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(theme::s_8())
                            .child(
                                theme::type_caption(div())
                                    .text_color(theme::text_muted())
                                    .child(if self.full_repo_mode {
                                        t!("hub.default_full_repo_hint").into_owned()
                                    } else {
                                        format!(
                                            "{}: {} / {}",
                                            t!("hub.scope_partial"),
                                            self.selected_files.len(),
                                            self.repo_files.len()
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(theme::s_6())
                                    .child(
                                        Button::new(
                                            "btn-hub-select-all",
                                            t!("hub.select_all_full").into_owned(),
                                        )
                                        .variant(if self.full_repo_mode {
                                            ButtonVariant::Primary
                                        } else {
                                            ButtonVariant::Standard
                                        })
                                        .size(ButtonSize::Small)
                                        .on_click(
                                            cx.listener(|this, _ev, _w, cx| {
                                                this.select_all_files(cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        Button::new(
                                            "btn-hub-select-none",
                                            t!("hub.select_none").into_owned(),
                                        )
                                        .variant(ButtonVariant::Standard)
                                        .size(ButtonSize::Small)
                                        .on_click(
                                            cx.listener(|this, _ev, _w, cx| {
                                                this.clear_file_selection(cx);
                                            }),
                                        ),
                                    ),
                            ),
                    );

                    let mut grouped: BTreeMap<String, Vec<(usize, &HubFile)>> = BTreeMap::new();
                    for (idx, file) in self.repo_files.iter().take(FILES_LIMIT).enumerate() {
                        let dir = file
                            .filename
                            .rsplit_once('/')
                            .map_or_else(String::new, |(d, _)| d.to_owned());
                        grouped.entry(dir).or_default().push((idx, file));
                    }

                    for (dir, entries) in grouped {
                        let is_subdir = !dir.is_empty();
                        if is_subdir {
                            let depth = dir.matches('/').count();
                            let dir_indent = theme::s_12() * (depth as f32);
                            files_card = files_card.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(theme::s_6())
                                    .pl(theme::s_8() + dir_indent)
                                    .pr(theme::s_8())
                                    .py(theme::s_4())
                                    .mt(theme::s_4())
                                    .rounded(theme::r_4())
                                    .bg(theme::wash())
                                    .border_l_2()
                                    .border_color(theme::signal_line())
                                    .child(
                                        theme::type_mono(div())
                                            .text_color(theme::signal())
                                            .child(format!("📁 {dir}/")),
                                    )
                                    .child(
                                        theme::type_caption(div())
                                            .text_color(theme::text_muted())
                                            .child(format!("({})", entries.len())),
                                    ),
                            );
                        }

                        let entry_count = entries.len();
                        for (pos, (idx, file)) in entries.into_iter().enumerate() {
                            let checked =
                                self.full_repo_mode || self.selected_files.contains(&file.filename);
                            let leaf_name = file
                                .filename
                                .rsplit_once('/')
                                .map_or(file.filename.as_str(), |(_, leaf)| leaf)
                                .to_owned();
                            let size_text = file.size_bytes.map_or_else(
                                || t!("hub.size_unknown").into_owned(),
                                |bytes| format!("{:.2} GiB", bytes as f64 / GIB),
                            );
                            let meta = match &file.sha256 {
                                Some(sha) if sha.len() >= 12 => {
                                    format!("{size_text}  ·  SHA-256: {}…", &sha[..12])
                                }
                                _ => size_text,
                            };
                            let fname_toggle = file.filename.clone();
                            let url_copy = file.download_url.clone();
                            let row_indent = if is_subdir {
                                let depth = dir.matches('/').count() + 1;
                                theme::s_16() + theme::s_12() * ((depth - 1) as f32)
                            } else {
                                theme::s_8()
                            };
                            let branch = if !is_subdir {
                                ""
                            } else if pos + 1 == entry_count {
                                "└ "
                            } else {
                                "├ "
                            };
                            files_card = files_card.child(
                                div()
                                    .id(format!("hub-file-row-{idx}"))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(theme::s_8())
                                    .w_full()
                                    .min_w_0()
                                    .pl(row_indent)
                                    .pr(theme::s_8())
                                    .py(theme::s_6())
                                    .rounded(theme::r_6())
                                    .bg(if checked {
                                        theme::wash()
                                    } else {
                                        theme::card()
                                    })
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme::wash_strong()))
                                    .on_click(cx.listener(move |this, _ev, _w, cx| {
                                        this.toggle_file_selection(&fname_toggle, cx);
                                    }))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(theme::s_8())
                                            .flex_1()
                                            .min_w_0()
                                            .when(!branch.is_empty(), |el| {
                                                el.child(
                                                    theme::type_mono(div())
                                                        .text_color(theme::text_muted())
                                                        .child(branch),
                                                )
                                            })
                                            .child(
                                                theme::type_mono(div())
                                                    .text_color(if checked {
                                                        theme::signal()
                                                    } else {
                                                        theme::text_muted()
                                                    })
                                                    .child(if checked { "☑" } else { "☐" }),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .overflow_hidden()
                                                    .child(theme::type_mono(div()).child(leaf_name))
                                                    .child(theme::type_caption(div()).child(meta)),
                                            ),
                                    )
                                    .child(
                                        div().flex_shrink_0().child(
                                            Button::new(
                                                format!("btn-hub-copy-file-url-{idx}"),
                                                t!("hub.copy_url_action"),
                                            )
                                            .variant(ButtonVariant::Standard)
                                            .size(ButtonSize::Small)
                                            .on_click(
                                                cx.listener(move |this, _ev, _w, cx| {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(url_copy.clone()),
                                                    );
                                                    this.notice = Some(
                                                        t!("hub.copied_url_notice").into_owned(),
                                                    );
                                                    cx.notify();
                                                }),
                                            ),
                                        ),
                                    ),
                            );
                        }
                    }
                }
            }
            root = root.child(files_card);
        }

        root
    }
}

const fn downloader_label(kind: DownloaderKind) -> &'static str {
    match kind {
        DownloaderKind::Auto => "自动最优 CLI",
        DownloaderKind::HfdAria2c => "hfd.sh + aria2c",
        DownloaderKind::HfCli => "hf CLI / uvx",
        DownloaderKind::ModelScopeCli => "modelscope CLI / uvx",
        DownloaderKind::BuiltinHttp => "内置 HTTP 断点续传",
    }
}

fn http_part_path_for_task(task: &DownloadTask) -> Option<PathBuf> {
    let expected = task.files.first()?;
    let leaf = expected
        .filename
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(&expected.filename);
    let mut part = task.local_dir.join(sanitize_segment(leaf)).into_os_string();
    part.push(".part");
    Some(PathBuf::from(part))
}

fn http_part_bytes_for_task(task: &DownloadTask) -> u64 {
    http_part_path_for_task(task)
        .and_then(|path| std::fs::metadata(path).ok())
        .map_or(0, |meta| meta.len())
}

fn redact_url_for_log(raw: &str) -> String {
    let without_fragment = raw.split('#').next().unwrap_or(raw);
    let without_query = without_fragment
        .split('?')
        .next()
        .unwrap_or(without_fragment);
    let Some((scheme, rest)) = without_query.split_once("://") else {
        return without_query.to_owned();
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(authority_end);
    let host = authority.rsplit('@').next().unwrap_or(authority);
    format!("{scheme}://{host}{path}")
}

fn now_unix_ms() -> u64 {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    u64::try_from(ms).unwrap_or(u64::MAX)
}

fn discover_basalt_in_dir(dir: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        if depth == 0 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, depth - 1, out);
            } else if path.is_file()
                && path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                    e.eq_ignore_ascii_case("basalt") || e.eq_ignore_ascii_case("gguf")
                })
            {
                out.push(path);
            }
        }
    }
    let mut found = Vec::new();
    walk(dir, 3, &mut found);
    found
}

fn sanitize_segment(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "model.basalt".to_owned()
    } else {
        cleaned
    }
}
