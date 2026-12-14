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

    use super::{is_pid_alive, resolve_relaunch_exe_from};

    #[test]
    fn current_process_is_reported_alive_and_zero_is_not() {
        assert!(is_pid_alive(std::process::id()));
        assert!(!is_pid_alive(0));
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
