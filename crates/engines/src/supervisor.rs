//! Non-blocking inference engine process supervisor with seamless UI handoff (`adopt` / `detach`).
//!
//! Engine stdout/stderr are redirected directly to `data/logs/basalt-engine.log` and tailed
//! asynchronously so that restarting or upgrading `basalt-ui.exe` never causes `BrokenPipe` in
//! the running `basalt.exe` process. A small `data/runtime.json` lease records the active PID and
//! port so a newly launched UI instance automatically adopts the running engine without reloading
//! model weights.

use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use basalt_platform::job::{is_pid_alive, terminate_pid};
use parking_lot::Mutex;

use crate::contract::{EngineError, LaunchSpec};
use crate::raw_args::{SpeedSummary, parse_basalt_done_line};

/// Maximum number of console log lines retained in memory for the Logs view.
const MAX_LOG_LINES: usize = 1000;

/// Maximum number of tail lines preloaded into memory when adopting an already-running engine.
const ADOPT_PRELOAD_LINES: usize = 200;

/// Persisted runtime lease written to `data/runtime.json` while an engine is active.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RuntimeLease {
    /// OS process ID of the running engine.
    pub pid: u32,
    /// Local TCP port served by the engine.
    pub port: u16,
    /// Display name / label of the launched engine or model.
    pub model_name: String,
    /// Log file receiving the engine's stdout/stderr.
    pub log_file: PathBuf,
    /// HTTP health probe path (e.g. `/health`).
    #[serde(default = "default_health_path")]
    pub health_path: String,
}

fn default_health_path() -> String {
    "/health".to_owned()
}

impl RuntimeLease {
    /// Reads a lease from `path`, returning `None` if absent or malformed.
    #[must_use]
    pub fn load(path: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&raw).ok()
    }

    /// Writes this lease to `path` as pretty-printed JSON.
    pub fn save(&self, path: &Path) {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, text);
        }
    }

    /// Removes the lease file at `path` if it exists.
    pub fn clear(path: &Path) {
        let _ = std::fs::remove_file(path);
    }
}

/// Live lifecycle status of the supervised engine process.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum EngineStatus {
    /// No engine process is running.
    #[default]
    Idle,
    /// Process spawned and loading weights (polling `/health`).
    Starting {
        /// Model name being loaded.
        model_name: String,
        /// Assigned engine TCP port.
        port: u16,
        /// Latest health detail (e.g. loading progress if reported).
        detail: String,
    },
    /// Engine answered HTTP 200 on `/health` and is ready for inference.
    Ready {
        /// Running model display name.
        model_name: String,
        /// Assigned engine TCP port.
        port: u16,
    },
    /// Engine exited unexpectedly or refused settings (exit code 78 = config refused).
    Failed {
        /// Human-readable error summary.
        message: String,
        /// Process exit code if available.
        exit_code: Option<i32>,
    },
}

enum ProcessHandle {
    Owned(Child),
    Adopted { pid: u32 },
}

enum PollExit {
    Running,
    Exited(Option<i32>),
}

impl ProcessHandle {
    fn pid(&self) -> u32 {
        match self {
            Self::Owned(child) => child.id(),
            Self::Adopted { pid } => *pid,
        }
    }

    /// Checks whether the managed process is still alive or has exited.
    fn poll_exit(&mut self) -> PollExit {
        match self {
            Self::Owned(child) => match child.try_wait() {
                Ok(Some(status)) => PollExit::Exited(status.code()),
                Ok(None) => PollExit::Running,
                Err(_) => PollExit::Exited(None),
            },
            Self::Adopted { pid } => {
                if is_pid_alive(*pid) {
                    PollExit::Running
                } else {
                    PollExit::Exited(None)
                }
            }
        }
    }

    fn kill(&mut self) {
        match self {
            Self::Owned(child) => {
                let _ = child.kill();
                let _ = child.wait();
            }
            Self::Adopted { pid } => {
                let _ = terminate_pid(*pid);
            }
        }
    }
}

struct RunningHandle {
    process: ProcessHandle,
    stop_flag: Arc<AtomicBool>,
}

struct SupervisorInner {
    status: EngineStatus,
    logs: VecDeque<String>,
    latest_speed: Option<SpeedSummary>,
    running: Option<RunningHandle>,
}

/// Thread-safe handle managing at most one active engine process for v0.1.
#[derive(Clone)]
pub struct Supervisor {
    inner: Arc<Mutex<SupervisorInner>>,
    log_file: PathBuf,
    runtime_file: PathBuf,
}

impl Supervisor {
    /// Creates a new idle supervisor writing engine output to `logs_dir/basalt-engine.log` and
    /// runtime lease metadata beside `logs_dir` (`runtime.json`).
    pub fn new(logs_dir: &Path) -> Self {
        let runtime_file = logs_dir
            .parent()
            .map_or_else(|| logs_dir.join("runtime.json"), |p| p.join("runtime.json"));
        Self::with_runtime_file(logs_dir, runtime_file)
    }

    /// Creates a new idle supervisor with an explicit `runtime_file` path.
    pub fn with_runtime_file(logs_dir: &Path, runtime_file: PathBuf) -> Self {
        Self {
            inner: Arc::new(Mutex::new(SupervisorInner {
                status: EngineStatus::Idle,
                logs: VecDeque::with_capacity(256),
                latest_speed: None,
                running: None,
            })),
            log_file: logs_dir.join("basalt-engine.log"),
            runtime_file,
        }
    }

    /// Returns a cheap snapshot of the current [`EngineStatus`].
    pub fn status(&self) -> EngineStatus {
        self.inner.lock().status.clone()
    }

    /// Returns a copy of recent stdout/stderr lines.
    pub fn logs(&self) -> Vec<String> {
        self.inner.lock().logs.iter().cloned().collect()
    }

    /// Returns the OS PID of the currently running engine process, if any.
    pub fn pid(&self) -> Option<u32> {
        self.inner.lock().running.as_ref().map(|h| h.process.pid())
    }

    /// Returns the most recently parsed Basalt `[server] ... done ...` speed metrics.
    pub fn latest_speed(&self) -> Option<SpeedSummary> {
        self.inner.lock().latest_speed.clone()
    }

    /// Clears the in-memory log buffer (the on-disk log file is preserved).
    pub fn clear_logs(&self) {
        self.inner.lock().logs.clear();
    }

    /// Appends a single diagnostic/setup line to the in-memory log buffer and on-disk log file.
    pub fn append_log(&self, line: String) {
        if let Some(parent) = self.log_file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut guard = self.inner.lock();
        push_log_locked(&mut guard.logs, &self.log_file, line);
    }

    /// Returns the on-disk path of the engine log file (`data/logs/basalt-engine.log`).
    #[must_use]
    pub fn log_file_path(&self) -> &Path {
        &self.log_file
    }

    /// Attempts to adopt an already-running engine recorded in `data/runtime.json`.
    ///
    /// Returns `true` when a live engine process was adopted without interrupting it.
    pub fn adopt_if_running(&self) -> bool {
        let Some(lease) = RuntimeLease::load(&self.runtime_file) else {
            return false;
        };
        if !is_pid_alive(lease.pid) {
            RuntimeLease::clear(&self.runtime_file);
            return false;
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let (preloaded, tail_offset) = preload_log_tail(&lease.log_file, ADOPT_PRELOAD_LINES);

        let initial_status = match poll_health(lease.port, &lease.health_path) {
            Some(HealthProbe::Ready) => EngineStatus::Ready {
                model_name: lease.model_name.clone(),
                port: lease.port,
            },
            Some(HealthProbe::Loading(detail)) => EngineStatus::Starting {
                model_name: lease.model_name.clone(),
                port: lease.port,
                detail,
            },
            None => EngineStatus::Starting {
                model_name: lease.model_name.clone(),
                port: lease.port,
                detail: "adopting".to_owned(),
            },
        };

        {
            let mut inner = self.inner.lock();
            if inner.running.is_some() {
                return false;
            }
            for line in preloaded {
                if let Some(speed) = parse_basalt_done_line(&line) {
                    inner.latest_speed = Some(speed);
                }
                if inner.logs.len() >= MAX_LOG_LINES {
                    inner.logs.pop_front();
                }
                inner.logs.push_back(line);
            }
            let notice = format!(
                "[basalt-ui] adopted running engine {} (pid={}, port={})",
                lease.model_name, lease.pid, lease.port
            );
            if inner.logs.len() >= MAX_LOG_LINES {
                inner.logs.pop_front();
            }
            inner.logs.push_back(notice);
            inner.status = initial_status;
            inner.running = Some(RunningHandle {
                process: ProcessHandle::Adopted { pid: lease.pid },
                stop_flag: Arc::clone(&stop_flag),
            });
        }

        let tail_inner = Arc::clone(&self.inner);
        let tail_log_path = lease.log_file.clone();
        let tail_stop = Arc::clone(&stop_flag);
        basalt_platform::spawn_thread("basalt-log-tail", move || {
            tail_log_file(&tail_log_path, tail_offset, &tail_stop, &tail_inner);
        });

        let mon_inner = Arc::clone(&self.inner);
        let mon_log = self.log_file.clone();
        let mon_runtime = self.runtime_file.clone();
        basalt_platform::spawn_thread("basalt-health", move || {
            monitor_loop(
                &mon_inner,
                &mon_log,
                &mon_runtime,
                &stop_flag,
                &lease.model_name,
                lease.port,
                &lease.health_path,
            );
        });

        true
    }

    /// Spawns the engine described by `spec` and begins non-blocking log tailing + health polling.
    pub fn start(&self, model_name: String, spec: &LaunchSpec) -> Result<(), EngineError> {
        let mut inner = self.inner.lock();
        if inner.running.is_some() {
            return Err(EngineError::AlreadyRunning);
        }

        if let Some(parent) = self.log_file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        let out_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log_file)?;
        let err_file = out_file.try_clone()?;
        let start_offset = out_file.metadata().map_or(0, |m| m.len());

        let mut cmd = Command::new(&spec.executable);
        cmd.args(&spec.args)
            .current_dir(&spec.working_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::from(out_file))
            .stderr(Stdio::from(err_file));

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
        }

        let child = cmd.spawn()?;
        let pid = child.id();
        let stop_flag = Arc::new(AtomicBool::new(false));

        let lease = RuntimeLease {
            pid,
            port: spec.port,
            model_name: model_name.clone(),
            log_file: self.log_file.clone(),
            health_path: spec.health_path.clone(),
        };
        lease.save(&self.runtime_file);

        inner.status = EngineStatus::Starting {
            model_name: model_name.clone(),
            port: spec.port,
            detail: "starting".to_owned(),
        };
        push_log_locked(
            &mut inner.logs,
            &self.log_file,
            format!(
                "[basalt-ui] launching {} (pid={pid}, port={})",
                spec.executable.display(),
                spec.port
            ),
        );
        inner.running = Some(RunningHandle {
            process: ProcessHandle::Owned(child),
            stop_flag: Arc::clone(&stop_flag),
        });
        drop(inner);

        let tail_inner = Arc::clone(&self.inner);
        let tail_log_path = self.log_file.clone();
        let tail_stop = Arc::clone(&stop_flag);
        basalt_platform::spawn_thread("basalt-log-tail", move || {
            tail_log_file(&tail_log_path, start_offset, &tail_stop, &tail_inner);
        });

        let mon_inner = Arc::clone(&self.inner);
        let mon_log = self.log_file.clone();
        let mon_runtime = self.runtime_file.clone();
        let port = spec.port;
        let health_path = spec.health_path.clone();
        basalt_platform::spawn_thread("basalt-health", move || {
            monitor_loop(
                &mon_inner,
                &mon_log,
                &mon_runtime,
                &stop_flag,
                &model_name,
                port,
                &health_path,
            );
        });

        Ok(())
    }

    /// Detaches from the running engine without killing it and preserves `data/runtime.json` so
    /// a newly launched `basalt-ui.exe` can adopt it seamlessly.
    pub fn detach(&self) {
        let running = {
            let mut inner = self.inner.lock();
            inner.running.take()
        };
        if let Some(handle) = running {
            handle.stop_flag.store(true, Ordering::Relaxed);
        }
    }

    /// Stops any running (owned or adopted) engine process and clears `data/runtime.json`.
    pub fn stop(&self) {
        let running = {
            let mut inner = self.inner.lock();
            inner.status = EngineStatus::Idle;
            push_log_locked(
                &mut inner.logs,
                &self.log_file,
                "[basalt-ui] stopping engine".to_owned(),
            );
            inner.running.take()
        };

        RuntimeLease::clear(&self.runtime_file);

        if let Some(mut handle) = running {
            handle.stop_flag.store(true, Ordering::Relaxed);
            handle.process.kill();
        }
    }
}

fn push_log_locked(logs: &mut VecDeque<String>, log_file: &Path, line: String) {
    if logs.len() >= MAX_LOG_LINES {
        logs.pop_front();
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(log_file) {
        let _ = writeln!(file, "{line}");
    }
    logs.push_back(line);
}

fn preload_log_tail(log_file: &Path, max_lines: usize) -> (Vec<String>, u64) {
    let Ok(mut file) = std::fs::File::open(log_file) else {
        return (Vec::new(), 0);
    };
    let end_offset = file.metadata().map_or(0, |m| m.len());
    // Read at most the last 64 KiB so large historical logs never slow startup.
    let seek_start = end_offset.saturating_sub(64 * 1024);
    let _ = file.seek(SeekFrom::Start(seek_start));
    let mut buf = String::new();
    let _ = file.read_to_string(&mut buf);
    let mut lines: Vec<String> = buf.lines().map(str::to_owned).collect();
    if lines.len() > max_lines {
        lines.drain(..lines.len() - max_lines);
    }
    (lines, end_offset)
}

fn tail_log_file(
    log_file: &Path,
    mut offset: u64,
    stop_flag: &Arc<AtomicBool>,
    inner: &Arc<Mutex<SupervisorInner>>,
) {
    let mut pending = String::new();
    while !stop_flag.load(Ordering::Relaxed) {
        if let Ok(mut file) = std::fs::File::open(log_file) {
            let len = file.metadata().map_or(0, |m| m.len());
            if len < offset {
                offset = 0;
            }
            if len > offset && file.seek(SeekFrom::Start(offset)).is_ok() {
                let mut reader = BufReader::new(file);
                let mut chunk = String::new();
                while let Ok(read) = reader.read_line(&mut chunk) {
                    if read == 0 {
                        break;
                    }
                    offset += read as u64;
                    pending.push_str(&chunk);
                    chunk.clear();
                    if pending.ends_with('\n') {
                        let line = pending.trim_end_matches(['\r', '\n']).to_owned();
                        pending.clear();
                        if !line.is_empty() && !line.starts_with("[basalt-ui] ") {
                            let speed = parse_basalt_done_line(&line);
                            let mut guard = inner.lock();
                            if let Some(summary) = speed {
                                guard.latest_speed = Some(summary);
                            }
                            if guard.logs.len() >= MAX_LOG_LINES {
                                guard.logs.pop_front();
                            }
                            guard.logs.push_back(line);
                        }
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

fn monitor_loop(
    inner: &Arc<Mutex<SupervisorInner>>,
    log_file: &Path,
    runtime_file: &Path,
    stop_flag: &Arc<AtomicBool>,
    model_name: &str,
    port: u16,
    health_path: &str,
) {
    while !stop_flag.load(Ordering::Relaxed) {
        let exited = {
            let mut guard = inner.lock();
            match guard.running.as_mut() {
                Some(handle) => match handle.process.poll_exit() {
                    PollExit::Exited(code) => {
                        guard.running = None;
                        RuntimeLease::clear(runtime_file);
                        let msg = if code == Some(78) {
                            "Basalt refused launch settings (exit code 78); check context/KV/VRAM"
                                .to_owned()
                        } else if let Some(c) = code {
                            format!("Engine exited unexpectedly (exit code: {c})")
                        } else {
                            "Engine exited unexpectedly".to_owned()
                        };
                        push_log_locked(&mut guard.logs, log_file, format!("[basalt-ui] {msg}"));
                        guard.status = EngineStatus::Failed {
                            message: msg,
                            exit_code: code,
                        };
                        true
                    }
                    PollExit::Running => false,
                },
                None => true,
            }
        };

        if exited {
            return;
        }

        if let Some(probe) = poll_health(port, health_path) {
            let mut guard = inner.lock();
            if guard.running.is_some() {
                guard.status = match probe {
                    HealthProbe::Ready => EngineStatus::Ready {
                        model_name: model_name.to_owned(),
                        port,
                    },
                    HealthProbe::Loading(detail) => EngineStatus::Starting {
                        model_name: model_name.to_owned(),
                        port,
                        detail,
                    },
                };
            }
        }

        std::thread::sleep(Duration::from_millis(400));
    }
}

enum HealthProbe {
    Ready,
    Loading(String),
}

fn poll_health(port: u16, health_path: &str) -> Option<HealthProbe> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(250)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));

    let req = format!(
        "GET {health_path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).ok()?;

    let mut resp = String::new();
    let _ = stream.read_to_string(&mut resp);
    let status_line = resp.lines().next()?;
    let body = resp.split_once("\r\n\r\n").map_or("", |(_, b)| b);

    if status_line.contains(" 200 ") {
        if body.contains("\"loaded\":false") || body.contains("\"loaded\": false") {
            return Some(HealthProbe::Loading("loading weights".to_owned()));
        }
        return Some(HealthProbe::Ready);
    }
    if status_line.contains(" 503 ") {
        return Some(HealthProbe::Loading("loading weights (503)".to_owned()));
    }
    None
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn runtime_lease_roundtrips_and_stale_lease_is_cleared_on_adopt() {
        let dir = TempDir::new().expect("tempdir");
        let logs_dir = dir.path().join("logs");
        let runtime_file = dir.path().join("runtime.json");
        let lease = RuntimeLease {
            pid: 999_999_999,
            port: 51262,
            model_name: "basalt.exe".to_owned(),
            log_file: logs_dir.join("basalt-engine.log"),
            health_path: "/health".to_owned(),
        };
        lease.save(&runtime_file);
        assert_eq!(RuntimeLease::load(&runtime_file), Some(lease));

        let sup = Supervisor::with_runtime_file(&logs_dir, runtime_file.clone());
        assert!(!sup.adopt_if_running());
        assert!(!runtime_file.exists(), "stale lease should be removed");
    }
}
