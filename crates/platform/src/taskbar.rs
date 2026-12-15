//! Native Windows taskbar progress indicator driven through `ITaskbarList3`.
//!
//! While Basalt UI is serving inference requests it shows the OS-native indeterminate-progress
//! animation under its taskbar icon (the sliding capsule on Windows 11); once the last request
//! finishes the plain running-app indicator is restored. All Win32/COM FFI stays inside this
//! module; non-Windows builds expose an inert stub that always reports success.

/// Win32 window class of the hidden tray message window created by [`crate::tray`]. It never
/// carries a taskbar button, so main-window discovery skips it.
const TRAY_WINDOW_CLASS: &str = "BasaltUiTrayWindowClass";

/// Shows (`true`) or hides (`false`) the native taskbar progress indicator of this process.
///
/// `true` selects the indeterminate-progress animation; `false` restores the plain running-app
/// indicator. The call is idempotent, cheap, and never blocks the caller: when the main window
/// or the taskbar COM interface is unavailable it returns `false` and the caller is expected to
/// fail open and retry on its next tick.
pub fn set_taskbar_progress(active: bool) -> bool {
    #[cfg(windows)]
    {
        win_impl::set_taskbar_progress_win(active)
    }
    #[cfg(not(windows))]
    {
        let _ = active;
        true
    }
}

#[cfg(windows)]
mod win_impl {
    use std::ffi::c_void;

    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, RPC_E_CHANGED_MODE, S_FALSE, S_OK};
    use windows_sys::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoCreateInstance,
        CoInitializeEx, CoUninitialize,
    };
    use windows_sys::Win32::UI::Shell::{TBPF_INDETERMINATE, TBPF_NOPROGRESS, TaskbarList};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetWindowLongPtrW,
        GetWindowThreadProcessId, IsWindowVisible, WS_CAPTION, WS_EX_TOOLWINDOW,
    };

    use super::TRAY_WINDOW_CLASS;

    /// IID of `ITaskbarList3`. `windows-sys` 0.59 ships the `TaskbarList` CLSID and the
    /// `TBPF_*` constants but no interface binding, so the vtable is declared locally with only
    /// the slots needed up to `SetProgressState` (IUnknown + ITaskbarList + ITaskbarList2 +
    /// the first `ITaskbarList3` method).
    const IID_ITASKBAR_LIST3: windows_sys::core::GUID =
        windows_sys::core::GUID::from_u128(0xea1afb91_9e28_4b86_90e9_9e9f8a5eefaf);

    #[repr(C)]
    struct ITaskbarList3 {
        lp_vtbl: *const ITaskbarList3Vtbl,
    }

    #[repr(C)]
    struct ITaskbarList3Vtbl {
        query_interface: unsafe extern "system" fn(
            *const ITaskbarList3,
            *const c_void,
        ) -> windows_sys::core::HRESULT,
        add_ref: unsafe extern "system" fn(*const ITaskbarList3) -> u32,
        release: unsafe extern "system" fn(*const ITaskbarList3) -> u32,
        hr_init: unsafe extern "system" fn(*const ITaskbarList3) -> windows_sys::core::HRESULT,
        add_tab:
            unsafe extern "system" fn(*const ITaskbarList3, HWND) -> windows_sys::core::HRESULT,
        delete_tab:
            unsafe extern "system" fn(*const ITaskbarList3, HWND) -> windows_sys::core::HRESULT,
        activate_tab:
            unsafe extern "system" fn(*const ITaskbarList3, HWND) -> windows_sys::core::HRESULT,
        set_active_alt:
            unsafe extern "system" fn(*const ITaskbarList3, HWND) -> windows_sys::core::HRESULT,
        mark_fullscreen_window: unsafe extern "system" fn(
            *const ITaskbarList3,
            HWND,
            i32,
        ) -> windows_sys::core::HRESULT,
        set_progress_value: unsafe extern "system" fn(
            *const ITaskbarList3,
            HWND,
            u64,
            u64,
        ) -> windows_sys::core::HRESULT,
        set_progress_state: unsafe extern "system" fn(
            *const ITaskbarList3,
            HWND,
            i32,
        ) -> windows_sys::core::HRESULT,
    }

    /// Preference order for candidate top-level windows of this process; the highest-ranked
    /// window wins when several belong to the process.
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum WindowTarget {
        /// Hidden helper window such as the tray message window.
        Tray,
        /// Top-level window without a caption (utility or IME helper).
        NoCaption,
        /// Captioned window that is not currently visible (hidden into the system tray).
        CaptionedHidden,
        /// Visible captioned tool window.
        MainTool,
        /// Visible captioned window without the tool-window extended style: the main window.
        Main,
    }

    struct EnumState {
        pid: u32,
        best_hwnd: HWND,
        best_target: WindowTarget,
    }

    pub(super) fn set_taskbar_progress_win(active: bool) -> bool {
        let Some(hwnd) = find_main_window() else {
            return false;
        };
        // The COM apartment is initialized per call because the UI thread's COM state belongs to
        // the embedding runtime, and the indicator only flips a few times per inference session.
        // SAFETY: A null reserved pointer and the documented `COINIT_APARTMENTTHREADED` flag are
        // valid arguments for this thread.
        let init_hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
        let mut own_apartment = init_hr == S_OK || init_hr == S_FALSE;
        if !own_apartment && init_hr == RPC_E_CHANGED_MODE {
            // SAFETY: The thread already runs in an MTA apartment, so the documented
            // `COINIT_MULTITHREADED` initialization matches the existing state.
            let mta_hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32) };
            own_apartment = mta_hr == S_OK || mta_hr == S_FALSE;
        }
        if !own_apartment {
            return false;
        }
        let applied = with_taskbar_list(|this| {
            let state = if active {
                TBPF_INDETERMINATE
            } else {
                TBPF_NOPROGRESS
            };
            // SAFETY: `this` points to the live `ITaskbarList3` created by `CoCreateInstance`.
            let vtbl_ptr = unsafe { (*this).lp_vtbl };
            // SAFETY: `vtbl_ptr` is the vtable stored inside that live interface object.
            let vtbl = unsafe { &*vtbl_ptr };
            // SAFETY: `hwnd` is a valid window handle of this process and `state` is one of the
            // documented `TBPFLAG` values.
            let hr = unsafe { (vtbl.set_progress_state)(this, hwnd, state) };
            hr == S_OK
        });
        if own_apartment {
            // SAFETY: Balances the successful `CoInitializeEx` above on this thread.
            unsafe { CoUninitialize() };
        }
        applied
    }

    /// Creates the process taskbar list COM object, runs `f` with it, and releases it again.
    fn with_taskbar_list(f: impl FnOnce(*const ITaskbarList3) -> bool) -> bool {
        // `&raw const` on a const item needs a real place, so copy both GUIDs to locals first.
        let clsid = TaskbarList;
        let iid = IID_ITASKBAR_LIST3;
        let mut raw: *mut c_void = std::ptr::null_mut();
        // SAFETY: `clsid` and `iid` are valid GUIDs and `raw` is a valid out-parameter
        // receiving the created interface pointer.
        let hr = unsafe {
            CoCreateInstance(
                &raw const clsid,
                std::ptr::null_mut(),
                CLSCTX_INPROC_SERVER,
                &raw const iid,
                &raw mut raw,
            )
        };
        if hr != S_OK || raw.is_null() {
            return false;
        }
        let this = raw.cast::<ITaskbarList3>().cast_const();
        // SAFETY: `CoCreateInstance` wrote a valid `ITaskbarList3` pointer into `raw`.
        let vtbl_ptr = unsafe { (*this).lp_vtbl };
        // SAFETY: `vtbl_ptr` is the vtable stored inside that live interface object.
        let vtbl = unsafe { &*vtbl_ptr };
        // SAFETY: `this` is the live `ITaskbarList3` created above; `HrInit` must be called
        // before any other `ITaskbarList` method.
        let init_hr = unsafe { (vtbl.hr_init)(this) };
        let result = init_hr == S_OK && f(this);
        // SAFETY: The interface was created by `CoCreateInstance` above and is released exactly
        // once here; the returned reference count is intentionally ignored.
        unsafe {
            (vtbl.release)(this);
        }
        result
    }

    /// Returns the HWND whose taskbar button should carry the progress indicator: the best
    /// top-level window of this process, or `None` while no suitable window exists yet.
    fn find_main_window() -> Option<HWND> {
        let mut state = EnumState {
            pid: std::process::id(),
            best_hwnd: std::ptr::null_mut(),
            best_target: WindowTarget::Tray,
        };
        // SAFETY: `state` lives for the entire synchronous `EnumWindows` call.
        unsafe {
            EnumWindows(Some(enum_window_proc), (&raw mut state) as LPARAM);
        }
        (state.best_target > WindowTarget::Tray).then_some(state.best_hwnd)
    }

    unsafe extern "system" fn enum_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to the stack `EnumState` passed to `EnumWindows`, which
        // outlives this synchronous callback.
        let state = unsafe { &mut *(lparam as *mut EnumState) };
        let mut win_pid: u32 = 0;
        // SAFETY: Reads the owning PID of `hwnd`.
        let owner_pid = unsafe {
            GetWindowThreadProcessId(hwnd, &raw mut win_pid);
            win_pid
        };
        if owner_pid != state.pid {
            return 1;
        }
        let mut class_buf = [0u16; 64];
        let buf_cap = i32::try_from(class_buf.len()).unwrap_or(64);
        // SAFETY: Reads the Win32 window class name into `class_buf`.
        let class_len = unsafe { GetClassNameW(hwnd, class_buf.as_mut_ptr(), buf_cap) };
        let class_name = String::from_utf16_lossy(&class_buf[..class_len.max(0) as usize]);
        let target = if class_name == TRAY_WINDOW_CLASS {
            WindowTarget::Tray
        } else {
            classify_app_window(hwnd)
        };
        if target > state.best_target {
            state.best_hwnd = hwnd;
            state.best_target = target;
        }
        1
    }

    /// Scores a non-tray top-level window of this process for taskbar-button ownership.
    fn classify_app_window(hwnd: HWND) -> WindowTarget {
        // SAFETY: `hwnd` is a valid top-level window handle from the enumeration callback.
        let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
        // SAFETY: `hwnd` is a valid top-level window handle from the enumeration callback.
        let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
        // SAFETY: `hwnd` is a valid top-level window handle from the enumeration callback.
        let visible = unsafe { IsWindowVisible(hwnd) } != 0;
        match (
            (style & WS_CAPTION) != 0,
            visible,
            (ex_style & WS_EX_TOOLWINDOW) != 0,
        ) {
            (true, true, false) => WindowTarget::Main,
            (true, true, true) => WindowTarget::MainTool,
            (true, false, _) => WindowTarget::CaptionedHidden,
            (false, _, _) => WindowTarget::NoCaption,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::set_taskbar_progress;

    /// A bare test process owns no main window yet, so the indicator cannot be applied and the
    /// call must report `false` instead of failing loudly or blocking.
    #[cfg(windows)]
    #[test]
    fn reports_failure_while_no_main_window_exists() {
        assert!(!set_taskbar_progress(true));
        assert!(!set_taskbar_progress(false));
    }

    /// Non-Windows builds expose an inert stub that always succeeds.
    #[cfg(not(windows))]
    #[test]
    fn stub_always_succeeds() {
        assert!(set_taskbar_progress(true));
        assert!(set_taskbar_progress(false));
    }
}
