//! Persistent registry of download tasks, external-drop detection and SHA-256 verification.
//!
//! This module owns the on-disk bookkeeping for the `basalt-hub` downloader:
//!
//! * [`DownloadStore`] is a JSON backed list of [`DownloadTask`] values that survives restarts.
//! * [`prepare_task_directory`] and [`cleanup_placeholder`] manage the small
//!   `.basalt-download.part` marker that makes a target directory visible to the user.
//! * [`detect_external_files_ready`] reports whether every expected artifact has already been
//!   dropped into the destination directory by the user or by another tool.
//! * [`verify_task_hashes`] hashes the finished artifacts and maps the result onto a
//!   [`HashVerifyState`].

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Name of the placeholder that is written into a freshly prepared task directory.
const PLACEHOLDER_NAME: &str = ".basalt-download.part";

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

fn is_placeholder(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == PLACEHOLDER_NAME)
}

/// Returns `true` when `candidate` still has a partial-download companion beside it.
///
/// aria2c (used by hfd) writes sparse files at their final logical length while downloading and
/// keeps a `.aria2` control file until every piece is complete; the built-in HTTP downloader
/// uses a `.part` sibling until the final rename. Either companion means the artifact is not
/// ready even when its size already equals the expected size.
fn has_incomplete_sidecar(candidate: &Path) -> bool {
    let mut aria2 = candidate.as_os_str().to_os_string();
    aria2.push(".aria2");
    let mut part = candidate.as_os_str().to_os_string();
    part.push(".part");
    Path::new(&aria2).exists() || Path::new(&part).exists()
}

fn remove_file_quietly(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) | Err(_) => {}
    }
}

fn remove_dir_quietly(path: &Path) {
    match fs::remove_dir_all(path) {
        Ok(()) | Err(_) => {}
    }
}

fn remove_path_quietly(path: &Path) {
    let Ok(file_type) = fs::symlink_metadata(path).map(|meta| meta.file_type()) else {
        return;
    };
    if file_type.is_dir() {
        remove_dir_quietly(path);
    } else {
        remove_file_quietly(path);
    }
}

fn truncate_middle(value: &str, keep: usize) -> String {
    if value.len() <= keep * 2 {
        return value.to_string();
    }
    let head = &value[..keep];
    let tail = &value[value.len() - keep..];
    format!("{head}…{tail}")
}

/// Which downloader the hub should delegate the transfer to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DownloaderKind {
    /// Pick the best available downloader at runtime.
    #[default]
    Auto,
    /// Delegate to `aria2c` in the `hfd` helper mode.
    HfdAria2c,
    /// Delegate to the official `huggingface-cli` binary.
    HfCli,
    /// Delegate to the `modelscope` command line tool.
    ModelScopeCli,
    /// Use the built-in resumable HTTP downloader.
    BuiltinHttp,
}

/// Lifecycle state of a single [`DownloadTask`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskStatus {
    /// Waiting for a worker slot.
    #[default]
    Queued,
    /// Bytes are currently being transferred.
    Downloading,
    /// Temporarily suspended by the user.
    Paused,
    /// Transfer finished, integrity verification in progress.
    Verifying,
    /// Transfer and verification succeeded.
    Completed,
    /// Verification found a digest mismatch.
    HashMismatch,
    /// The transfer or verification failed unrecoverably.
    Failed,
    /// The user cancelled the task.
    Cancelled,
}

/// Outcome of the SHA-256 verification pass for a task.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HashVerifyState {
    /// No verification has been attempted yet.
    #[default]
    Pending,
    /// Every available digest matched its expectation.
    Verified,
    /// At least one digest did not match.
    Mismatch,
    /// Nothing to verify because no expectation exists.
    Unavailable,
}

/// A single artifact that is expected to live inside a task directory.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ExpectedFile {
    /// File name (optionally repository relative) of the artifact.
    pub filename: String,
    /// Expected size in bytes when the source advertises it.
    pub size_bytes: Option<u64>,
    /// Expected lowercase SHA-256 digest when the source advertises it.
    pub expected_sha256: Option<String>,
    /// Direct download URL of the artifact.
    pub download_url: String,
}

impl ExpectedFile {
    /// Builds an expectation with only a file name and download URL.
    #[must_use]
    pub fn new(filename: impl Into<String>, download_url: impl Into<String>) -> Self {
        Self {
            filename: filename.into(),
            size_bytes: None,
            expected_sha256: None,
            download_url: download_url.into(),
        }
    }
}

/// Runtime record of a detached CLI download process.
///
/// Stored inside [`DownloadTask`] while a detached downloader (hfd/aria2c, hf CLI, ...) is
/// launched for the task. The running process writes its own log and exit-code files; the
/// process identity (PID + OS creation time) lets a restarted UI adopt the run instead of
/// starting a duplicate download.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DetachedRun {
    /// PID of the detached wrapper process.
    pub pid: u32,
    /// Named Windows Job Object holding the whole detached process tree (empty when unavailable).
    #[serde(default)]
    pub job_name: String,
    /// OS process creation time in unix milliseconds (0 when unavailable on this platform).
    pub process_created_unix_ms: u64,
    /// Log file receiving the detached process stdout/stderr.
    pub log_file: PathBuf,
    /// File where the wrapper writes its exit code when the downloader finishes.
    pub exit_file: PathBuf,
    /// Time the run was launched in unix milliseconds.
    pub started_unix_ms: u64,
}

/// A single tracked download.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DownloadTask {
    /// Stable task identifier.
    pub id: String,
    /// Repository identifier on the remote source.
    pub repo_id: String,
    /// Human readable source label shown in the UI.
    pub source_label: String,
    /// Whether a mirror is used for this task.
    pub using_mirror: bool,
    /// Downloader backend selected for this task.
    pub downloader: DownloaderKind,
    /// Label of the runner that picked the task up.
    pub runner_label: String,
    /// Directory the artifacts are written into.
    pub local_dir: PathBuf,
    /// Whether the whole repository is downloaded.
    pub full_repo: bool,
    /// Artifacts expected inside [`Self::local_dir`].
    pub files: Vec<ExpectedFile>,
    /// Current lifecycle state.
    pub status: TaskStatus,
    /// Current hash verification state.
    pub hash_state: HashVerifyState,
    /// Free form human readable verification detail.
    pub hash_detail: Option<String>,
    /// Free form human readable error description.
    pub error: Option<String>,
    /// Creation time in unix milliseconds.
    pub created_unix_ms: u64,
    /// Detached CLI process currently responsible for this task, when applicable.
    #[serde(default)]
    pub run: Option<DetachedRun>,
}

impl DownloadTask {
    /// Creates a task in the [`TaskStatus::Queued`] state.
    #[must_use]
    pub fn queued(id: impl Into<String>, repo_id: impl Into<String>, local_dir: PathBuf) -> Self {
        let repo_id = repo_id.into();
        let source_label = repo_id.clone();
        Self {
            id: id.into(),
            repo_id,
            source_label,
            using_mirror: false,
            downloader: DownloaderKind::default(),
            runner_label: String::new(),
            local_dir,
            full_repo: false,
            files: Vec::new(),
            status: TaskStatus::default(),
            hash_state: HashVerifyState::default(),
            hash_detail: None,
            error: None,
            created_unix_ms: now_unix_ms(),
            run: None,
        }
    }
}

/// Result of a [`verify_task_hashes`] invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HashCheckOutcome {
    /// Aggregated verification state.
    pub state: HashVerifyState,
    /// Human readable explanation of the outcome.
    pub detail: String,
    /// Files whose digest matched their expectation.
    pub verified_paths: Vec<PathBuf>,
}

/// JSON persisted list of [`DownloadTask`] values.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DownloadStore {
    /// Known tasks, newest first.
    #[serde(default)]
    pub tasks: Vec<DownloadTask>,
}

impl DownloadStore {
    /// Reads a store from `path`, returning an empty store when missing or corrupt.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Self>(&raw).ok())
            .unwrap_or_default()
    }

    /// Writes the store as pretty JSON to `path`, creating parent directories if needed.
    ///
    /// # Errors
    ///
    /// Returns an error when the parent directory cannot be created, the serialization fails or
    /// the file cannot be written.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let mut payload = serde_json::to_vec_pretty(self)
            .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
        payload.push(b'\n');
        fs::write(path, payload)
    }

    /// Replaces the task with the same [`DownloadTask::id`] or inserts it at the front.
    pub fn upsert(&mut self, task: DownloadTask) {
        match self
            .tasks
            .iter()
            .position(|existing| existing.id == task.id)
        {
            Some(index) => self.tasks[index] = task,
            None => self.tasks.insert(0, task),
        }
    }

    /// Removes the task with the given identifier.
    ///
    /// When `delete_files` is `true` the downloaded directory/files are also removed from disk;
    /// when `false`, only the download record is removed and all local files are preserved untouched.
    pub fn remove(&mut self, id: &str, delete_files: bool) -> Option<DownloadTask> {
        let index = self.tasks.iter().position(|task| task.id == id)?;
        let task = self.tasks.remove(index);
        if delete_files {
            remove_path_quietly(&task.local_dir);
        }
        Some(task)
    }
}

/// Creates the destination directory and writes a `.basalt-download.part` placeholder that names
/// `repo_id` so the user immediately sees where artifacts belong and can drop files into it.
///
/// # Errors
///
/// Returns an error when the directory or the placeholder cannot be created.
pub fn prepare_task_directory(local_dir: &Path, repo_id: &str) -> io::Result<PathBuf> {
    fs::create_dir_all(local_dir)?;
    let body = format!("basalt-hub download placeholder\nrepository: {repo_id}\n");
    fs::write(local_dir.join(PLACEHOLDER_NAME), body)?;
    Ok(local_dir.to_path_buf())
}

/// Removes the `.basalt-download.part` placeholder when it is present.
pub fn cleanup_placeholder(local_dir: &Path) {
    let placeholder = local_dir.join(PLACEHOLDER_NAME);
    if placeholder.is_file() {
        remove_file_quietly(&placeholder);
    }
}

/// Returns `true` when every expected artifact already exists in [`DownloadTask::local_dir`],
/// is not a partial download and, when a size is known, matches it exactly.
#[must_use]
pub fn detect_external_files_ready(task: &DownloadTask) -> bool {
    if task.files.is_empty() {
        return false;
    }
    task.files.iter().all(|expected| {
        let leaf = Path::new(&expected.filename)
            .file_name()
            .map_or_else(|| Path::new(&expected.filename), Path::new);
        let candidates = [
            task.local_dir.join(&expected.filename),
            task.local_dir.join(leaf),
        ];
        let Some(path) = candidates
            .iter()
            .map(|candidate| (candidate, candidate.as_path()))
            .find(|(candidate, _)| {
                candidate.is_file()
                    && !is_placeholder(candidate)
                    && !has_incomplete_sidecar(candidate)
            })
        else {
            return false;
        };
        let (candidate, resolved) = path;
        let _ = resolved;
        let Ok(metadata) = fs::metadata(candidate) else {
            return false;
        };
        if !metadata.is_file() {
            return false;
        }
        let len = metadata.len();
        match expected.size_bytes {
            Some(size) => len == size && len > 0,
            None => len > 0,
        }
    })
}

/// Removes incomplete CLI artifacts beside expected files before switching to HTTP fallback.
///
/// Only files that belong to the task's expected artifacts are touched: `.aria2` control files
/// and the incomplete target/sparse files themselves. `.part` sidecars are deliberately
/// preserved because they are the built-in HTTP downloader's resume checkpoint.
#[must_use]
pub fn cleanup_cli_partials_for_http(task: &DownloadTask) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    for expected in &task.files {
        let leaf = Path::new(&expected.filename)
            .file_name()
            .map_or_else(|| Path::new(&expected.filename), Path::new);
        let mut candidates = vec![
            task.local_dir.join(&expected.filename),
            task.local_dir.join(leaf),
        ];
        candidates.sort();
        candidates.dedup();
        for candidate in candidates {
            if is_placeholder(&candidate) {
                continue;
            }
            let mut aria2 = candidate.as_os_str().to_os_string();
            aria2.push(".aria2");
            let aria2_path = PathBuf::from(aria2);
            if aria2_path.is_file() && fs::remove_file(&aria2_path).is_ok() {
                removed.push(aria2_path);
            }
            if candidate.is_file() && fs::remove_file(&candidate).is_ok() {
                removed.push(candidate);
            }
        }
    }
    removed
}

/// Hashes the artifacts of `task` and maps the result onto a [`HashCheckOutcome`].
///
/// Files are looked up by their expected name first and by the leaf name of that path second.
/// Digests are compared case-insensitively.
#[must_use]
pub fn verify_task_hashes(task: &DownloadTask) -> HashCheckOutcome {
    let mut expectations: Vec<(PathBuf, String)> = Vec::new();
    for expected in &task.files {
        let leaf = Path::new(&expected.filename)
            .file_name()
            .map_or_else(|| Path::new(&expected.filename), Path::new);
        let candidates = [
            task.local_dir.join(&expected.filename),
            task.local_dir.join(leaf),
        ];
        let Some(path) = candidates
            .iter()
            .map(PathBuf::as_path)
            .find(|candidate| candidate.is_file() && !is_placeholder(candidate))
        else {
            continue;
        };
        let digest = expected
            .expected_sha256
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_ascii_lowercase);
        if let Some(digest) = digest {
            expectations.push((path.to_path_buf(), digest));
        }
    }

    if expectations.is_empty() {
        return HashCheckOutcome {
            state: HashVerifyState::Unavailable,
            detail: "no expected sha256 digests available for this task".to_string(),
            verified_paths: Vec::new(),
        };
    }

    let mut verified_paths = Vec::new();
    let mut mismatches: Vec<String> = Vec::new();
    for (path, expected) in &expectations {
        let name = path.file_name().map_or_else(
            || path.display().to_string(),
            |value| value.to_string_lossy().into_owned(),
        );
        let Ok(actual) = crate::download::sha256_file(path) else {
            mismatches.push(format!("{name}: expected {expected}, actual unreadable"));
            continue;
        };
        let actual = actual.trim().to_ascii_lowercase();
        if actual == *expected {
            verified_paths.push(path.clone());
        } else {
            mismatches.push(format!(
                "{name}: expected {}, actual {}",
                truncate_middle(expected, 8),
                truncate_middle(&actual, 8)
            ));
        }
    }

    if !mismatches.is_empty() {
        return HashCheckOutcome {
            state: HashVerifyState::Mismatch,
            detail: mismatches.join("; "),
            verified_paths,
        };
    }

    HashCheckOutcome {
        state: HashVerifyState::Verified,
        detail: format!(
            "all {} file(s) match their sha256 digest",
            verified_paths.len()
        ),
        verified_paths,
    }
}

/// Returns a unique task identifier of the form `dl-<hex>`.
#[must_use]
pub fn new_task_id() -> String {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let millis = now_unix_ms();
    format!("dl-{millis:016x}-{sequence:04x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, bytes).expect("write file");
    }

    fn task_in(dir: &Path, files: Vec<ExpectedFile>) -> DownloadTask {
        DownloadTask {
            id: new_task_id(),
            repo_id: "basalt/basalt-1b".to_string(),
            source_label: "huggingface".to_string(),
            using_mirror: false,
            downloader: DownloaderKind::Auto,
            runner_label: "runner-0".to_string(),
            local_dir: dir.to_path_buf(),
            full_repo: false,
            files,
            status: TaskStatus::Downloading,
            hash_state: HashVerifyState::Pending,
            hash_detail: None,
            error: None,
            created_unix_ms: now_unix_ms(),
            run: None,
        }
    }

    #[test]
    fn ignores_partial_sidecars_even_when_size_matches() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let dir =
            prepare_task_directory(&temp.path().join("partial"), "org/partial").expect("prepare");
        write_file(&dir.join("model.basalt"), &[7u8; 16]);
        let task = task_in(
            &dir,
            vec![ExpectedFile {
                filename: "model.basalt".to_string(),
                size_bytes: Some(16),
                expected_sha256: None,
                download_url: "http://x/model.basalt".to_string(),
            }],
        );
        assert!(detect_external_files_ready(&task), "clean file is ready");

        write_file(&dir.join("model.basalt.aria2"), b"control");
        assert!(
            !detect_external_files_ready(&task),
            "aria2c sparse file with control sidecar must not be ready"
        );
        fs::remove_file(dir.join("model.basalt.aria2")).expect("remove aria2 sidecar");

        write_file(&dir.join("model.basalt.part"), b"partial");
        assert!(
            !detect_external_files_ready(&task),
            "HTTP .part sibling must not be ready"
        );
        fs::remove_file(dir.join("model.basalt.part")).expect("remove part sidecar");
        assert!(detect_external_files_ready(&task), "sidecars removed");
    }

    #[test]
    fn http_fallback_cleanup_removes_cli_partials_but_preserves_part_and_unrelated_files() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let local_dir = temp.path();
        let mut nested = ExpectedFile::new("nested/model.basalt", "http://x/model.basalt");
        nested.size_bytes = Some(5);
        let task = task_in(local_dir, vec![nested]);

        write_file(&local_dir.join("nested").join("model.basalt"), b"sparse");
        write_file(&local_dir.join("nested").join("model.basalt.aria2"), b"ctl");
        write_file(&local_dir.join("model.basalt"), b"leaf-sparse");
        write_file(&local_dir.join("model.basalt.aria2"), b"ctl");
        write_file(&local_dir.join("model.basalt.part"), b"partial");
        write_file(&local_dir.join("unrelated.bin"), b"keep");

        let removed = cleanup_cli_partials_for_http(&task);
        assert!(removed.contains(&local_dir.join("nested").join("model.basalt")));
        assert!(removed.contains(&local_dir.join("nested").join("model.basalt.aria2")));
        assert!(removed.contains(&local_dir.join("model.basalt")));
        assert!(removed.contains(&local_dir.join("model.basalt.aria2")));
        assert!(!local_dir.join("nested").join("model.basalt").exists());
        assert!(!local_dir.join("nested").join("model.basalt.aria2").exists());
        assert!(!local_dir.join("model.basalt").exists());
        assert!(!local_dir.join("model.basalt.aria2").exists());
        assert!(
            local_dir.join("model.basalt.part").exists(),
            "HTTP resume checkpoint must be preserved"
        );
        assert!(local_dir.join("unrelated.bin").exists());
    }

    #[test]
    fn store_roundtrip_and_remove_with_and_without_files() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let store_path = temp.path().join("state").join("store.json");

        let store = DownloadStore::load(&store_path);
        assert!(store.tasks.is_empty());

        let mut store = DownloadStore::default();
        let first_dir = prepare_task_directory(&temp.path().join("a"), "org/a").expect("prepare a");
        let second_dir =
            prepare_task_directory(&temp.path().join("b"), "org/b").expect("prepare b");

        let mut first = task_in(
            &first_dir,
            vec![ExpectedFile::new("model.gguf", "http://x/1")],
        );
        first.files[0].size_bytes = Some(4);
        let second = task_in(
            &second_dir,
            vec![ExpectedFile::new("model.gguf", "http://x/2")],
        );

        store.upsert(first.clone());
        store.upsert(second.clone());
        store.save(&store_path).expect("save store");

        let loaded = DownloadStore::load(&store_path);
        assert_eq!(loaded.tasks.len(), 2);
        assert_eq!(loaded.tasks[0], second);

        let first_id = first.id.clone();
        first.status = TaskStatus::Completed;
        store.upsert(first);
        assert_eq!(store.tasks.len(), 2, "upsert must replace by id");

        write_file(&first_dir.join("model.gguf"), b"abcd");
        write_file(&second_dir.join("model.gguf"), b"wxyz");

        let removed = store.remove(&first_id, false).expect("remove first");
        assert_eq!(removed.id, first_id);
        assert!(
            first_dir.join("model.gguf").exists(),
            "files preserved when delete_files=false"
        );
        assert!(first_dir.exists(), "directory kept when delete_files=false");
        assert!(second_dir.join("model.gguf").exists());

        let removed = store.remove(&second.id, true).expect("remove second");
        assert_eq!(removed.id, second.id);
        assert!(!second_dir.exists(), "directory removed with files");
        assert!(store.remove(&second.id, false).is_none());
    }

    #[test]
    fn detects_external_drop_in_files_matching_size() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let dir = prepare_task_directory(&temp.path().join("drop"), "org/drop").expect("prepare");
        write_file(&dir.join("model.gguf"), b"12345");

        let partial = ExpectedFile {
            filename: "model.gguf".to_string(),
            size_bytes: Some(5),
            expected_sha256: None,
            download_url: "http://x/model.gguf".to_string(),
        };
        let mut task = task_in(&dir, vec![partial]);
        assert!(detect_external_files_ready(&task), "size matches");

        let wrong = ExpectedFile {
            filename: "model.gguf".to_string(),
            size_bytes: Some(6),
            expected_sha256: None,
            download_url: "http://x/model.gguf".to_string(),
        };
        task.files = vec![wrong];
        assert!(!detect_external_files_ready(&task), "size too small");

        task.files[0].size_bytes = Some(5);
        assert!(detect_external_files_ready(&task), "size matches");

        task.files.push(ExpectedFile::new(
            "nested/second.gguf",
            "http://x/second.gguf",
        ));
        assert!(!detect_external_files_ready(&task), "missing second file");

        write_file(&dir.join("second.gguf"), b"data");
        task.files[1].size_bytes = Some(4);
        assert!(detect_external_files_ready(&task), "leaf name resolved");

        task.files = Vec::new();
        assert!(!detect_external_files_ready(&task), "empty file list");
    }

    #[test]
    fn verifies_sha256_match_and_catches_mismatch() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let dir = prepare_task_directory(&temp.path().join("hash"), "org/hash").expect("prepare");
        write_file(&dir.join("model.gguf"), b"hello");
        let expected = crate::download::sha256_file(&dir.join("model.gguf")).expect("sha256");

        let mut task = task_in(
            &dir,
            vec![ExpectedFile {
                filename: "model.gguf".to_string(),
                size_bytes: Some(5),
                expected_sha256: Some(expected.clone()),
                download_url: "http://x/model.gguf".to_string(),
            }],
        );

        let outcome = verify_task_hashes(&task);
        assert_eq!(outcome.state, HashVerifyState::Verified);
        assert_eq!(outcome.verified_paths, vec![dir.join("model.gguf")]);

        task.files[0].expected_sha256 = Some(format!("{}ABCDEF0123456789", "0".repeat(40)));
        let outcome = verify_task_hashes(&task);
        assert_eq!(outcome.state, HashVerifyState::Mismatch);
        assert!(outcome.detail.contains("model.gguf"));
        assert!(outcome.detail.contains("expected"));
        assert!(outcome.verified_paths.is_empty());

        task.files[0].expected_sha256 = None;
        let outcome = verify_task_hashes(&task);
        assert_eq!(outcome.state, HashVerifyState::Unavailable);

        task.files[0].expected_sha256 = Some(expected.to_ascii_uppercase());
        assert_eq!(verify_task_hashes(&task).state, HashVerifyState::Verified);

        task.files[0].size_bytes = Some(5);
        write_file(&dir.join("model.gguf"), b"hello world");
        let outcome = verify_task_hashes(&task);
        assert_eq!(outcome.state, HashVerifyState::Mismatch, "content changed");

        assert!(new_task_id().starts_with("dl-"));
        assert_ne!(new_task_id(), new_task_id());
    }
}
