//! Process lifecycle guard that ties spawned engine subprocesses to Basalt UI.
//!
//! On Windows this wraps a Win32 Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`,
//! ensuring that closing or crashing Basalt UI immediately terminates any child `basalt.exe`
//! process and releases GPU VRAM.

use std::io;
use std::path::{Path, PathBuf};

/// RAII handle guarding one or more child engine processes.
pub struct ProcessGuard {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
}

// SAFETY: A Win32 Job Object handle is an opaque OS kernel handle that can be safely transferred
// between threads and closed on any thread.
#[cfg(windows)]
unsafe impl Send for ProcessGuard {}

// SAFETY: `ProcessGuard` only mutates/terminates through `&self` OS syscalls that are thread-safe
// on Win32 Job Object handles.
#[cfg(windows)]
unsafe impl Sync for ProcessGuard {}

impl ProcessGuard {
    /// Creates a new process guard configured to terminate assigned children on drop.
    pub fn new() -> io::Result<Self> {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::JobObjects::{
                CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            };

            // SAFETY: Passing null security attributes and null name creates an anonymous Job Object.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }

            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
                // SAFETY: `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` is a plain Win32 C struct where
                // zeroed fields mean "no limit set".
                unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

            let info_ptr: *const std::ffi::c_void = (&raw const info).cast();
            let info_len = std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;

            // SAFETY: `handle` is a valid Job Object handle and `info_ptr` points to an initialized
            // `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` of length `info_len`.
            let ok = unsafe {
                SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    info_ptr,
                    info_len,
                )
            };
            if ok == 0 {
                let err = io::Error::last_os_error();
                // SAFETY: `handle` is valid and owned exclusively here; close on error path.
                unsafe {
                    CloseHandle(handle);
                }
                return Err(err);
            }

            Ok(Self { handle })
        }
        #[cfg(not(windows))]
        {
            Ok(Self {})
        }
    }

    /// Assigns an existing child process (by OS PID) to this guard.
    pub fn assign_pid(&self, pid: u32) -> io::Result<()> {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
            use windows_sys::Win32::System::Threading::{
                OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
            };

            // SAFETY: `OpenProcess` is called with standard access rights for job assignment.
            let proc_handle = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) };
            if proc_handle.is_null() {
                return Err(io::Error::last_os_error());
            }

            // SAFETY: Both `self.handle` and `proc_handle` are valid kernel handles.
            let ok = unsafe { AssignProcessToJobObject(self.handle, proc_handle) };
            let err = if ok == 0 {
                Some(io::Error::last_os_error())
            } else {
                None
            };

            // SAFETY: `proc_handle` is owned by this function and must always be closed.
            unsafe {
                CloseHandle(proc_handle);
            }

            if let Some(err) = err {
                return Err(err);
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = pid;
            Ok(())
        }
    }

    /// Terminates every process currently assigned to this guard.
    pub fn terminate(&self) -> io::Result<()> {
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::JobObjects::TerminateJobObject;

            // SAFETY: `self.handle` is a valid Job Object handle owned by `self`.
            let ok = unsafe { TerminateJobObject(self.handle, 1) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            Ok(())
        }
    }
}

#[cfg(windows)]
impl Drop for ProcessGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;

        if !self.handle.is_null() {
            // SAFETY: `self.handle` is owned exclusively by `self` and closed once on drop.
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

/// Returns `true` when an OS process with `pid` is still running.
#[must_use]
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };

        // SAFETY: `OpenProcess` with `PROCESS_QUERY_LIMITED_INFORMATION` is read-only and safe
        // for any PID; handle is always closed before returning.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return false;
        }
        let mut exit_code: u32 = 0;
        // SAFETY: `handle` is valid and `exit_code` points to a stack `u32`.
        let ok = unsafe { GetExitCodeProcess(handle, &raw mut exit_code) };
        // SAFETY: `handle` is exclusively owned here.
        unsafe {
            CloseHandle(handle);
        }
        ok != 0 && exit_code == STILL_ACTIVE as u32
    }
    #[cfg(not(windows))]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
}

/// Terminates an existing OS process by `pid` (used when stopping an adopted engine process).
pub fn terminate_pid(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_TERMINATE, TerminateProcess,
        };

        // SAFETY: `OpenProcess` requests terminate permission for the target engine PID.
        let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
        if handle.is_null() {
            return false;
        }
        // SAFETY: `handle` is valid and owned by this function.
        let ok = unsafe { TerminateProcess(handle, 1) };
        // SAFETY: Always close the opened process handle.
        unsafe {
            CloseHandle(handle);
        }
        ok != 0
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("kill")
            .arg(pid.to_string())
            .status()
            .is_ok_and(|s| s.success())
    }
}

/// Spawns a detached helper process whose stdout/stderr are redirected to `log_path`.
///
/// On Windows the child is placed (suspended, then resumed) in the named Job Object
/// `job_name` **without** `KILL_ON_JOB_CLOSE`. Closing the UI therefore never stops an
/// in-flight model download, while [`terminate_job`] can later kill every process in the
/// run — including MSYS/Git Bash grandchildren whose Windows parent PID gets reparented away
/// from the wrapper process. The process is also created without a console window and in its
/// own process group so console control events from the UI never reach it.
///
/// Returns the PID of the spawned process; the caller records it together with
/// [`process_creation_unix_ms`] to recognise the same process after an app restart.
///
/// # Errors
///
/// Returns an I/O error when the log file or its parent directory cannot be created, the job
/// cannot be created, or the process cannot be spawned/assigned.
pub fn spawn_detached_command(
    program: &Path,
    args: &[std::ffi::OsString],
    cwd: Option<&Path>,
    log_path: &Path,
    job_name: &str,
) -> io::Result<u32> {
    use std::fs::{self, OpenOptions};

    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let log = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(log_path)?;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        use windows_sys::Win32::System::Threading::{ResumeThread, TerminateProcess};

        let stdin = std::fs::File::open("NUL")?;
        let log_clone = log.try_clone()?;
        for handle in [
            stdin.as_raw_handle(),
            log.as_raw_handle(),
            log_clone.as_raw_handle(),
        ] {
            // SAFETY: handles are valid and owned by the local File values for this call.
            if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) }
                == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        let job = create_named_job(job_name)?;
        let created =
            match create_suspended_process(program, args, cwd, &stdin, &log, &log_clone, true) {
                Ok(pi) => pi,
                // CREATE_BREAKAWAY_FROM_JOB is refused when the UI itself runs inside a job that
                // forbids breakaway; retry without it so nested-job assignment can still work.
                Err(err) if err.raw_os_error() == Some(5) => {
                    create_suspended_process(program, args, cwd, &stdin, &log, &log_clone, false)?
                }
                Err(err) => {
                    close_handle_quiet(job);
                    return Err(err);
                }
            };
        // SAFETY: job and created.hProcess are valid handles for this call.
        if unsafe { AssignProcessToJobObject(job, created.hProcess) } == 0 {
            let err = io::Error::last_os_error();
            // SAFETY: created.hProcess is a valid process handle owned by this call.
            unsafe {
                let _ = TerminateProcess(created.hProcess, 1);
            }
            close_handle_quiet(created.hThread);
            close_handle_quiet(created.hProcess);
            close_handle_quiet(job);
            return Err(err);
        }
        // SAFETY: created.hThread is the suspended primary thread handle.
        if unsafe { ResumeThread(created.hThread) } == u32::MAX {
            let err = io::Error::last_os_error();
            // Terminate the reserved job process before closing every handle.
            let _ = terminate_job_handle(job);
            close_handle_quiet(created.hThread);
            close_handle_quiet(created.hProcess);
            close_handle_quiet(job);
            return Err(err);
        }
        let pid = created.dwProcessId;
        close_handle_quiet(created.hThread);
        close_handle_quiet(created.hProcess);
        close_handle_quiet(job);
        Ok(pid)
    }
    #[cfg(not(windows))]
    {
        let _ = job_name;
        use std::process::{Command, Stdio};
        let mut cmd = Command::new(program);
        cmd.args(args);
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::from(log.try_clone()?));
        cmd.stderr(Stdio::from(log.try_clone()?));
        let child = cmd.spawn()?;
        let pid = child.id();
        // Dropping Child never terminates the process; the detached downloader keeps running.
        drop(child);
        Ok(pid)
    }
}

#[cfg(windows)]
fn close_handle_quiet(handle: windows_sys::Win32::Foundation::HANDLE) {
    use windows_sys::Win32::Foundation::CloseHandle;

    if !handle.is_null() {
        // SAFETY: callers transfer ownership of a valid Win32 handle exactly once.
        unsafe { CloseHandle(handle) };
    }
}

#[cfg(windows)]
fn terminate_job_handle(job: windows_sys::Win32::Foundation::HANDLE) -> bool {
    use windows_sys::Win32::System::JobObjects::TerminateJobObject;

    // SAFETY: job is a valid job handle owned by the caller.
    unsafe { TerminateJobObject(job, 1) != 0 }
}

#[cfg(windows)]
fn create_named_job(job_name: &str) -> io::Result<windows_sys::Win32::Foundation::HANDLE> {
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::System::JobObjects::CreateJobObjectW;

    let wide: Vec<u16> = job_name.encode_utf16().chain(std::iter::once(0)).collect();
    // The handle must be inheritable: the detached child inherits a copy and keeps the named
    // job alive after this process closes its handle, so a restarted UI can reopen the job by
    // name with OpenJobObjectW and terminate every descendant.
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 1,
    };
    // SAFETY: attributes is a valid SECURITY_ATTRIBUTES and wide is NUL-terminated.
    let handle = unsafe { CreateJobObjectW(&raw const attributes, wide.as_ptr()) };
    if handle.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(handle)
    }
}

#[cfg(windows)]
fn create_suspended_process(
    program: &Path,
    args: &[std::ffi::OsString],
    cwd: Option<&Path>,
    stdin: &std::fs::File,
    stdout: &std::fs::File,
    stderr: &std::fs::File,
    breakaway: bool,
) -> io::Result<windows_sys::Win32::System::Threading::PROCESS_INFORMATION> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED,
        CreateProcessW, PROCESS_INFORMATION, STARTF_USESHOWWINDOW, STARTF_USESTDHANDLES,
        STARTUPINFOW,
    };

    let command_line = build_windows_command_line(program, args);
    let mut command_wide: Vec<u16> = command_line
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let cwd_wide: Option<Vec<u16>> = cwd.map(|dir| {
        dir.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    });
    // SAFETY: STARTUPINFOW is a plain Win32 struct where zeroed fields are valid defaults.
    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    startup.dwFlags = STARTF_USESTDHANDLES | STARTF_USESHOWWINDOW;
    startup.wShowWindow = 0; // SW_HIDE
    startup.hStdInput = stdin.as_raw_handle().cast();
    startup.hStdOutput = stdout.as_raw_handle().cast();
    startup.hStdError = stderr.as_raw_handle().cast();
    // SAFETY: zeroed PROCESS_INFORMATION is a valid out-parameter buffer.
    let mut process_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let mut flags = CREATE_SUSPENDED | CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
    if breakaway {
        flags |= CREATE_BREAKAWAY_FROM_JOB;
    }
    // SAFETY: all pointers refer to live local buffers/handles for the duration of the call;
    // bInheritHandles=TRUE only inherits the explicitly inheritable std handles set above.
    let ok = unsafe {
        CreateProcessW(
            std::ptr::null(),
            command_wide.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            flags,
            std::ptr::null(),
            cwd_wide.as_ref().map_or(std::ptr::null(), Vec::as_ptr),
            &raw const startup,
            &raw mut process_info,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(process_info)
}

#[cfg(windows)]
fn build_windows_command_line(program: &Path, args: &[std::ffi::OsString]) -> String {
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(quote_windows_arg(program.as_os_str()));
    parts.extend(args.iter().map(|arg| quote_windows_arg(arg)));
    parts.join(" ")
}

#[cfg(windows)]
fn quote_windows_arg(arg: &std::ffi::OsStr) -> String {
    let text = arg.to_string_lossy();
    if !text.is_empty()
        && !text
            .chars()
            .any(|c| matches!(c, ' ' | '\t' | '\n' | '\u{0b}' | '"'))
    {
        return text.into_owned();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for ch in text.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..=(backslashes * 2) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            other => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(other);
            }
        }
    }
    for _ in 0..backslashes * 2 {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Terminates every process associated with the named Windows Job Object.
///
/// Returns `true` when the job existed and was terminated. Reopening by name works from a
/// restarted UI because the job is named and survives while its processes are alive.
#[must_use]
pub fn terminate_job(job_name: &str) -> bool {
    if job_name.is_empty() {
        return false;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{OpenJobObjectW, TerminateJobObject};

        const JOB_OBJECT_TERMINATE: u32 = 0x0008;
        let wide: Vec<u16> = job_name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: null attributes + a valid NUL-terminated name open the named job.
        let handle = unsafe { OpenJobObjectW(JOB_OBJECT_TERMINATE, 0, wide.as_ptr()) };
        if handle.is_null() {
            return false;
        }
        // SAFETY: handle is a valid owned job handle; TerminateJobObject kills all members.
        let ok = unsafe { TerminateJobObject(handle, 1) };
        // SAFETY: handle is owned exclusively by this function.
        unsafe { CloseHandle(handle) };
        ok != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Returns the OS creation time of `pid` as unix milliseconds, when available.
///
/// Pairing a PID with its creation time prevents a restarted UI from mistaking an unrelated
/// process that reused the same PID for the original downloader.
#[must_use]
pub fn process_creation_unix_ms(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
        use windows_sys::Win32::System::Threading::{
            GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };

        // SAFETY: OpenProcess with query-limited-information access is read-only for any PID.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return None;
        }
        let mut creation = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut exit = creation;
        let mut kernel = creation;
        let mut user = creation;
        // SAFETY: Every FILETIME pointer refers to a distinct stack value owned by this call.
        let ok = unsafe {
            GetProcessTimes(
                handle,
                &raw mut creation,
                &raw mut exit,
                &raw mut kernel,
                &raw mut user,
            )
        };
        // SAFETY: handle is valid and owned exclusively by this function.
        unsafe {
            CloseHandle(handle);
        }
        if ok == 0 {
            return None;
        }
        let ticks = (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);
        // FILETIME counts 100 ns ticks since 1601-01-01 UTC.
        Some((ticks / 10_000).saturating_sub(11_644_473_600_000))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Returns `true` when `pid` is alive and its creation time matches `created_unix_ms`.
///
/// A zero creation time falls back to a liveness check for platforms that cannot report it.
#[must_use]
pub fn process_is_same(pid: u32, created_unix_ms: u64) -> bool {
    // OpenProcess/GetProcessTimes can still read a just-exited process object while its PID is
    // held open, so liveness (GetExitCodeProcess == STILL_ACTIVE) must be checked as well.
    if pid == 0 || !is_pid_alive(pid) {
        return false;
    }
    match process_creation_unix_ms(pid) {
        Some(actual) => created_unix_ms == 0 || actual == created_unix_ms,
        // Platforms without creation-time reporting record 0 and rely on liveness only.
        None => created_unix_ms == 0,
    }
}

/// Terminates `pid` together with every child process below it.
///
/// A detached CLI download runs through an intermediate shell (bash -> hfd.sh -> aria2c);
/// killing only the recorded PID would leave aria2c running as an orphan that keeps writing
/// into the same destination.
#[must_use]
pub fn terminate_process_tree(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = Command::new("taskkill");
        cmd.args(["/PID", &pid.to_string(), "/T", "/F"]);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::null());
        cmd.stderr(Stdio::null());
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.status().is_ok_and(|status| status.success())
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        false
    }
}

/// Resolves the target executable to launch during a seamless UI restart.
///
/// When the currently running binary was hot-swapped aside to `basalt-ui.old.<stamp>.exe` and a
/// fresh sibling `basalt-ui.exe` exists beside it, this returns the fresh sibling so one click
/// upgrades into the new build automatically.
#[must_use]
pub fn resolve_relaunch_exe() -> Option<PathBuf> {
    let current = std::env::current_exe().ok()?;
    Some(resolve_relaunch_exe_from(&current))
}

fn resolve_relaunch_exe_from(current: &Path) -> PathBuf {
    let exe_name = if cfg!(windows) {
        "basalt-ui.exe"
    } else {
        "basalt-ui"
    };
    if let (Some(file_name), Some(parent)) = (
        current.file_name().and_then(std::ffi::OsStr::to_str),
        current.parent(),
    ) && file_name.to_ascii_lowercase().starts_with("basalt-ui.old.")
    {
        let sibling = parent.join(exe_name);
        if sibling.is_file() {
            return sibling;
        }
    }
    current.to_path_buf()
}

/// Spawns `exe_path` as an independent detached desktop process.
pub fn spawn_detached_exe(exe_path: &Path) -> io::Result<()> {
    let mut cmd = std::process::Command::new(exe_path);
    if let Some(parent) = exe_path.parent() {
        cmd.current_dir(parent);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    cmd.spawn().map(|_| ())
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::{
        is_pid_alive, process_creation_unix_ms, process_is_same, resolve_relaunch_exe_from,
        spawn_detached_command,
    };

    #[test]
    fn current_process_is_reported_alive_and_zero_is_not() {
        assert!(is_pid_alive(std::process::id()));
        assert!(!is_pid_alive(0));
    }

    #[test]
    fn process_identity_and_detached_spawn_redirect_output_to_log() {
        let temp = TempDir::new().expect("tempdir");
        let log_path = temp.path().join("nested").join("download.log");
        #[cfg(windows)]
        let (program, args) = (
            std::path::PathBuf::from("cmd.exe"),
            vec![
                std::ffi::OsString::from("/C"),
                std::ffi::OsString::from("echo detached-ok"),
            ],
        );
        #[cfg(not(windows))]
        let (program, args) = (
            std::path::PathBuf::from("/bin/sh"),
            vec![
                std::ffi::OsString::from("-c"),
                std::ffi::OsString::from("echo detached-ok"),
            ],
        );
        let job_name = format!("Local\\BasaltUI-DetachedTest-{}", std::process::id());
        let pid = spawn_detached_command(&program, &args, None, &log_path, &job_name)
            .expect("spawn detached");
        assert_ne!(pid, 0);
        let created = process_creation_unix_ms(pid);
        if let Some(created) = created {
            assert!(
                created > 1_500_000_000_000,
                "creation time looks like unix ms"
            );
            assert!(!process_is_same(pid, created.saturating_add(1)));
        }
        let self_created = process_creation_unix_ms(std::process::id());
        if let Some(created) = self_created {
            assert!(process_is_same(std::process::id(), created));
        }
        let mut contents = String::new();
        for _ in 0..40 {
            contents = std::fs::read_to_string(&log_path).unwrap_or_default();
            if contents.contains("detached-ok") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            contents.contains("detached-ok"),
            "detached child output must land in the log file: {contents:?}"
        );
        if let Some(created) = created {
            let mut exited = false;
            for _ in 0..40 {
                if !process_is_same(pid, created) {
                    exited = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            assert!(exited, "exited process must not match its old PID identity");
        }
    }

    #[test]
    fn relaunch_resolves_fresh_sibling_when_running_from_hot_swapped_old_exe() {
        let dir = TempDir::new().expect("tempdir");
        let old_exe = dir.path().join("basalt-ui.old.20261214-172500.exe");
        let fresh_exe = dir.path().join(if cfg!(windows) {
            "basalt-ui.exe"
        } else {
            "basalt-ui"
        });
        std::fs::write(&old_exe, b"old").expect("write old");
        assert_eq!(resolve_relaunch_exe_from(&old_exe), old_exe);

        std::fs::write(&fresh_exe, b"new").expect("write new");
        assert_eq!(resolve_relaunch_exe_from(&old_exe), fresh_exe);
    }
}
