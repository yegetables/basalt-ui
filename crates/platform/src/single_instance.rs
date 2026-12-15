//! Single-instance enforcement for Basalt UI.
//!
//! At most one `basalt-ui.exe` may run per Windows login session. The first instance creates a
//! named mutex in the session-scoped `Local\` namespace and holds it for the lifetime of the
//! process. A second launch finds the mutex already held, posts a registered "show window"
//! message to the running instance's hidden tray window (which restores and focuses the main
//! window through the normal tray action path), and exits without initializing anything else.
//!
//! Failure to create or open the mutex fails open: a missing single-instance guard must never
//! brick the application, so startup proceeds anyway and only a warning is logged.

use std::sync::OnceLock;

/// Named mutex used by the app. The `Local\` prefix scopes it to the current login session, so
/// different user sessions never see each other's instance.
pub const DEFAULT_MUTEX_NAME: &str = r"Local\BasaltUI-SingleInstance";

/// Environment variable that skips the single-instance check when set to exactly `1` (a
/// development convenience for running several copies side by side).
pub const ALLOW_MULTI_ENV: &str = "BASALT_UI_ALLOW_MULTI";

/// Result of a single-instance acquisition attempt.
#[derive(Debug)]
pub enum SingleInstance {
    /// This process holds the named mutex. Keep the guard alive until the application exits;
    /// dropping it releases the mutex and closes the handle.
    Running(SingleInstanceGuard),
    /// Another instance already holds the mutex. Its main window was signaled to show itself, and
    /// this process should exit immediately without initializing any other resources.
    AlreadyRunning,
    /// The mutex could not be created or opened, or the check was skipped via [`ALLOW_MULTI_ENV`].
    /// Startup proceeds without a guard (fail-open).
    Unavailable,
}

/// Guard holding the single-instance mutex until dropped.
///
/// On Windows the handle comes from `CreateMutexW`; dropping it calls `ReleaseMutex` followed by
/// `CloseHandle`, mirroring the cleanup Windows performs when a process exits without releasing.
/// On other platforms it is an inert placeholder because enforcement is Windows-only.
#[derive(Debug)]
pub struct SingleInstanceGuard {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        // SAFETY: `self.handle` came from `CreateMutexW` and has not been closed yet.
        unsafe {
            windows_sys::Win32::System::Threading::ReleaseMutex(self.handle);
        }
        // SAFETY: the handle is still open after the release call above.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

/// Encodes a string as a null-terminated UTF-16 buffer for Win32 calls.
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Returns the registered Win32 message id a second instance posts to ask the running instance to
/// show its main window.
///
/// `RegisterWindowMessageW` maps the same name to the same id in every process, and the tray
/// window procedure compares incoming messages against this id. Registration happens once per
/// process and is cached.
pub fn show_window_message() -> u32 {
    static MESSAGE_ID: OnceLock<u32> = OnceLock::new();
    *MESSAGE_ID.get_or_init(|| {
        let name = to_wide("BasaltUI.ShowWindow");
        // SAFETY: `name` is a null-terminated UTF-16 buffer owned by this closure.
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::RegisterWindowMessageW(name.as_ptr())
        }
    })
}

/// Attempts to become the single Basalt UI instance for the current login session.
///
/// The first caller in the session receives [`SingleInstance::Running`] holding the mutex guard;
/// later callers receive [`SingleInstance::AlreadyRunning`] after signaling the running
/// instance's window. Other failures return [`SingleInstance::Unavailable`] so startup always
/// proceeds.
pub fn acquire() -> SingleInstance {
    acquire_with_name(DEFAULT_MUTEX_NAME)
}

/// Same as [`acquire`] but with an explicit mutex name, which tests use to avoid colliding with
/// the real application instance.
pub fn acquire_with_name(mutex_name: &str) -> SingleInstance {
    acquire_with_name_inner(mutex_name, true)
}

/// Shared acquisition path; `signal_existing` is disabled in unit tests so they never
/// activate a real running app window as a side effect.
fn acquire_with_name_inner(mutex_name: &str, signal_existing: bool) -> SingleInstance {
    if std::env::var(ALLOW_MULTI_ENV).as_deref() == Ok("1") {
        log::debug!("{ALLOW_MULTI_ENV} is set; skipping the single-instance check");
        return SingleInstance::Unavailable;
    }
    #[cfg(windows)]
    {
        win_impl::acquire_win(mutex_name, signal_existing)
    }
    #[cfg(not(windows))]
    {
        let _ = (mutex_name, signal_existing);
        SingleInstance::Running(SingleInstanceGuard)
    }
}

#[cfg(windows)]
mod win_impl {
    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, HWND_BROADCAST, PostMessageW};

    use super::{SingleInstance, SingleInstanceGuard, to_wide};

    /// Waits briefly for the running instance's tray window to appear: the first instance may
    /// still be initializing when the second launch posts its signal.
    const ACTIVATE_ATTEMPTS: usize = 10;
    const ACTIVATE_RETRY_DELAY_MS: u64 = 100;

    pub(super) fn acquire_win(mutex_name: &str, signal_existing: bool) -> SingleInstance {
        let name = to_wide(mutex_name);
        // SAFETY: `name` is a null-terminated UTF-16 buffer; default security attributes and no
        // initial ownership request.
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            // SAFETY: reads the last-error code set by the `CreateMutexW` call above.
            let err = unsafe { GetLastError() };
            log::warn!("CreateMutexW({mutex_name}) failed with error {err}; starting anyway");
            return SingleInstance::Unavailable;
        }
        // SAFETY: reads the last-error code set by the `CreateMutexW` call above; `ERROR_ALREADY_EXISTS`
        // means another process in this session already owns the mutex.
        let last_error = unsafe { GetLastError() };
        if last_error == ERROR_ALREADY_EXISTS {
            // SAFETY: closes the handle opened by this acquisition attempt; the running instance
            // keeps its own.
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(handle);
            }
            if signal_existing {
                signal_running_instance();
            }
            return SingleInstance::AlreadyRunning;
        }
        SingleInstance::Running(SingleInstanceGuard { handle })
    }

    /// Posts the registered show-window message so the running instance restores its main window.
    ///
    /// Best effort: the hidden tray window may not exist yet, so the lookup retries briefly and
    /// finally falls back to a desktop broadcast. The second instance exits either way.
    fn signal_running_instance() {
        let msg = super::show_window_message();
        if msg == 0 {
            log::warn!("RegisterWindowMessageW failed; cannot signal the running instance");
            return;
        }
        let class = to_wide(crate::tray::TRAY_WINDOW_CLASS);
        for attempt in 0..ACTIVATE_ATTEMPTS {
            // SAFETY: `class` is a null-terminated UTF-16 buffer; no window title filter.
            let hwnd = unsafe { FindWindowW(class.as_ptr(), std::ptr::null()) };
            if !hwnd.is_null() {
                // SAFETY: posts a queued message to the tray window found above; the tray thread
                // delivers it through the normal `TrayAction::OpenWindow` path.
                let posted = unsafe { PostMessageW(hwnd, msg, 0, 0) };
                if posted != 0 {
                    return;
                }
                log::warn!("PostMessageW to the tray window failed (attempt {attempt})");
            }
            std::thread::sleep(std::time::Duration::from_millis(ACTIVATE_RETRY_DELAY_MS));
        }
        // SAFETY: broadcasts to every top-level window; windows that do not recognize the message
        // simply ignore it.
        let broadcast = unsafe { PostMessageW(HWND_BROADCAST, msg, 0, 0) };
        if broadcast == 0 {
            // SAFETY: reads the last-error code set by the broadcast call above.
            let err = unsafe { GetLastError() };
            log::warn!(
                "show-window broadcast failed with error {err}; the running instance keeps its window"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::{SingleInstance, acquire_with_name_inner, show_window_message};

    /// Unique mutex name per test so parallel `cargo test` threads never collide.
    fn unique_name(tag: &str) -> String {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        format!(
            r"Local\BasaltUI-SingleInstance-Test-{tag}-{}-{n}",
            std::process::id()
        )
    }

    #[test]
    fn first_acquisition_holds_and_second_reports_already_running() {
        let name = unique_name("basic");
        let guard = match acquire_with_name_inner(&name, false) {
            SingleInstance::Running(guard) => guard,
            other => panic!("expected Running, got {other:?}"),
        };
        // While the guard's handle is still open, a second acquisition in the same session must
        // observe the existing mutex via `ERROR_ALREADY_EXISTS`.
        assert!(matches!(
            acquire_with_name_inner(&name, false),
            SingleInstance::AlreadyRunning
        ));
        drop(guard);
    }

    #[test]
    fn dropping_the_guard_frees_the_mutex_again() {
        let name = unique_name("drop");
        let guard = match acquire_with_name_inner(&name, false) {
            SingleInstance::Running(guard) => guard,
            other => panic!("expected Running, got {other:?}"),
        };
        // Still held: a second attempt sees the existing instance.
        assert!(matches!(
            acquire_with_name_inner(&name, false),
            SingleInstance::AlreadyRunning
        ));
        drop(guard);
        // After the drop the mutex can be acquired again in the same process.
        assert!(matches!(
            acquire_with_name_inner(&name, false),
            SingleInstance::Running(_)
        ));
    }

    #[test]
    fn show_window_message_is_stable_and_registered() {
        let first = show_window_message();
        let second = show_window_message();
        assert_eq!(first, second);
        // A successful registration never returns 0.
        assert_ne!(first, 0);
    }

    #[test]
    #[cfg(not(windows))]
    fn stub_reports_running_without_enforcement() {
        assert!(matches!(
            super::acquire(),
            SingleInstance::Running(_) | SingleInstance::Unavailable
        ));
    }
}
