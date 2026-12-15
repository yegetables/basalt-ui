//! Native system tray icon, window show/hide helpers, and OS login startup registration.
//!
//! All Win32 FFI stays strictly isolated inside `basalt-platform`. The tray runs its own
//! lightweight hidden message-window thread so it never competes with GPUI's main event loop.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Window class of the hidden tray message window. Shared with the single-instance module,
/// which locates a running instance's tray window by this class name to post its
/// show-window signal.
pub const TRAY_WINDOW_CLASS: &str = "BasaltUiTrayWindowClass";

/// Actions triggered by the user from the system tray icon or its context menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayAction {
    /// Restore and focus the main Basalt UI window.
    OpenWindow,
    /// Stop the running Basalt inference engine without exiting Basalt UI.
    StopEngine,
    /// Stop any running engine and exit Basalt UI completely.
    Quit,
}

/// Localized labels shown in the system tray context menu.
#[derive(Clone, Debug)]
pub struct TrayLabels {
    /// Tooltip shown on mouse hover.
    pub tooltip: String,
    /// Menu item to open/restore the main window.
    pub open_window: String,
    /// Menu item to stop the running engine.
    pub stop_engine: String,
    /// Menu item to quit the application.
    pub quit: String,
}

/// Guard representing an active system tray icon thread.
pub struct TrayHandle {
    alive: Arc<AtomicBool>,
    #[cfg(windows)]
    hwnd: usize,
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
        #[cfg(windows)]
        if self.hwnd != 0 {
            use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
            // SAFETY: `self.hwnd` is the hidden message window created by `spawn_tray`.
            unsafe {
                PostMessageW(self.hwnd as _, WM_CLOSE, 0, 0);
            }
        }
    }
}

/// Spawns a background system tray icon with a right-click menu (`Open`, `Stop engine`, `Quit`).
pub fn spawn_tray<F>(labels: TrayLabels, on_action: F) -> Option<TrayHandle>
where
    F: Fn(TrayAction) + Send + Sync + 'static,
{
    #[cfg(windows)]
    {
        win_impl::spawn_tray_win(labels, Arc::new(on_action))
    }
    #[cfg(not(windows))]
    {
        let _ = (labels, on_action);
        None
    }
}

/// Shows (`true`) or hides (`false`) all top-level windows owned by the current process.
pub fn set_main_windows_visible(visible: bool) {
    #[cfg(windows)]
    win_impl::set_main_windows_visible_win(visible);
    #[cfg(not(windows))]
    let _ = visible;
}

/// Registers or removes Basalt UI from OS login autostart (`HKCU\...\Run` on Windows).
pub fn set_launch_at_startup(enabled: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        win_impl::set_launch_at_startup_win(enabled)
    }
    #[cfg(not(windows))]
    {
        let _ = enabled;
        Ok(())
    }
}

/// Applies the embedded application icon (Win32 resource ID `1`) to all top-level windows owned
/// by the current process so the titlebar, taskbar, and Alt-Tab switcher match `basalt-ui.exe`.
pub fn apply_app_icon_to_main_windows() {
    #[cfg(windows)]
    win_impl::apply_app_icon_to_main_windows_win();
}

#[cfg(windows)]
mod win_impl {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegDeleteValueW,
        RegOpenKeyExW, RegSetValueExW,
    };
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
        DispatchMessageW, EnumWindows, GWLP_USERDATA, GetCursorPos, GetMessageW, GetWindowLongPtrW,
        GetWindowThreadProcessId, ICON_BIG, ICON_SMALL, IDI_APPLICATION, IsWindow, LoadIconW,
        MF_SEPARATOR, MF_STRING, MSG, PostQuitMessage, RegisterClassW, SW_HIDE, SW_RESTORE,
        SW_SHOW, SendMessageW, SetForegroundWindow, SetWindowLongPtrW, ShowWindow, TPM_BOTTOMALIGN,
        TPM_LEFTALIGN, TrackPopupMenu, TranslateMessage, WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK,
        WM_LBUTTONUP, WM_RBUTTONUP, WM_SETICON, WM_USER, WNDCLASSW,
    };

    use super::{TrayAction, TrayHandle, TrayLabels};

    const WM_TRAYICON: u32 = WM_USER + 42;
    const CMD_OPEN: usize = 1001;
    const CMD_STOP_ENGINE: usize = 1002;
    const CMD_QUIT: usize = 1003;

    struct TrayContext {
        labels: TrayLabels,
        on_action: Arc<dyn Fn(TrayAction) + Send + Sync>,
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Win32 tray window setup and message loop"
    )]
    pub(super) fn spawn_tray_win(
        labels: TrayLabels,
        on_action: Arc<dyn Fn(TrayAction) + Send + Sync>,
    ) -> Option<TrayHandle> {
        let alive = Arc::new(AtomicBool::new(true));
        let hwnd_slot = Arc::new(AtomicUsize::new(0));
        let ready = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));

        let thread_hwnd = Arc::clone(&hwnd_slot);
        let thread_ready = Arc::clone(&ready);
        crate::spawn_thread("basalt-tray", move || {
            let class_name = to_wide(super::TRAY_WINDOW_CLASS);
            // SAFETY: Passing null returns the module handle for the current executable.
            let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };

            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(tray_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class_name.as_ptr(),
            };
            // SAFETY: `wc` is fully initialized with a valid null-terminated class name.
            unsafe {
                RegisterClassW(&raw const wc);
            }

            // SAFETY: Creates a hidden top-level message window with empty title for tray notifications.
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    std::ptr::null(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    hinstance,
                    std::ptr::null(),
                )
            };
            if hwnd.is_null() {
                let mut done = thread_ready.0.lock();
                *done = true;
                drop(done);
                thread_ready.1.notify_all();
                return;
            }

            let ctx_box = Box::new(TrayContext {
                labels: labels.clone(),
                on_action,
            });
            let ctx_ptr = Box::into_raw(ctx_box);
            // SAFETY: Stores the heap-allocated `TrayContext` pointer in this window's userdata.
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx_ptr as isize);
            }

            // SAFETY: `NOTIFYICONDATAW` is a plain Win32 C struct initialized to zero.
            let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = 1;
            nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            nid.uCallbackMessage = WM_TRAYICON;
            // SAFETY: Loads the embedded application icon (`MAKEINTRESOURCEW(1)`).
            let embedded_icon = unsafe { LoadIconW(hinstance, std::ptr::without_provenance(1)) };
            nid.hIcon = if embedded_icon.is_null() {
                // SAFETY: Falls back to the standard Win32 application icon when resource 1 is absent.
                unsafe { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION) }
            } else {
                embedded_icon
            };

            let tip_wide = to_wide(&labels.tooltip);
            let copy_len = tip_wide.len().min(nid.szTip.len().saturating_sub(1));
            nid.szTip[..copy_len].copy_from_slice(&tip_wide[..copy_len]);

            // SAFETY: Registers the tray icon for `hwnd`.
            unsafe {
                Shell_NotifyIconW(NIM_ADD, &raw const nid);
            }

            thread_hwnd.store(hwnd as usize, Ordering::Relaxed);
            {
                let mut done = thread_ready.0.lock();
                *done = true;
                drop(done);
                thread_ready.1.notify_all();
            }

            // SAFETY: `MSG` is a plain Win32 C struct filled by `GetMessageW`.
            let mut msg: MSG = unsafe { std::mem::zeroed() };
            // SAFETY: Standard Win32 message loop for the hidden tray window.
            while unsafe { GetMessageW(&raw mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
                // SAFETY: Translates virtual-key messages into character messages.
                unsafe {
                    TranslateMessage(&raw const msg);
                }
                // SAFETY: Dispatches the message to the hidden tray window procedure.
                unsafe {
                    DispatchMessageW(&raw const msg);
                }
            }

            // SAFETY: Removes the tray icon for `hwnd`.
            unsafe {
                Shell_NotifyIconW(NIM_DELETE, &raw const nid);
            }
            // SAFETY: Destroys the hidden tray window owned by this thread.
            unsafe {
                DestroyWindow(hwnd);
            }
            // SAFETY: Reclaims the `TrayContext` boxed via `Box::into_raw` above.
            unsafe {
                drop(Box::from_raw(ctx_ptr));
            }
        });

        {
            let mut done = ready.0.lock();
            while !*done {
                ready.1.wait(&mut done);
            }
        }

        let hwnd = hwnd_slot.load(Ordering::Relaxed);
        (hwnd != 0).then_some(TrayHandle { alive, hwnd })
    }

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_TRAYICON => {
                let event = (lparam as u32) & 0xFFFF;
                // SAFETY: `GWLP_USERDATA` holds our `TrayContext` pointer while `hwnd` is alive.
                let ctx_ptr =
                    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const TrayContext;
                if !ctx_ptr.is_null() {
                    // SAFETY: `ctx_ptr` is valid for the lifetime of `hwnd`.
                    let ctx = unsafe { &*ctx_ptr };
                    if event == WM_LBUTTONDBLCLK || event == WM_LBUTTONUP {
                        (ctx.on_action)(TrayAction::OpenWindow);
                    } else if event == WM_RBUTTONUP {
                        show_tray_menu(hwnd, &ctx.labels);
                    }
                }
                0
            }
            WM_COMMAND => {
                let cmd_id = wparam & 0xFFFF;
                // SAFETY: `GWLP_USERDATA` holds our `TrayContext` pointer while `hwnd` is alive.
                let ctx_ptr =
                    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const TrayContext;
                if !ctx_ptr.is_null() {
                    // SAFETY: `ctx_ptr` is valid for the lifetime of `hwnd`.
                    let ctx = unsafe { &*ctx_ptr };
                    match cmd_id {
                        CMD_OPEN => (ctx.on_action)(TrayAction::OpenWindow),
                        CMD_STOP_ENGINE => (ctx.on_action)(TrayAction::StopEngine),
                        CMD_QUIT => (ctx.on_action)(TrayAction::Quit),
                        _ => {}
                    }
                }
                0
            }
            WM_DESTROY => {
                // SAFETY: Signals the tray message loop to exit cleanly.
                unsafe {
                    PostQuitMessage(0);
                }
                0
            }
            registered => {
                // A second Basalt UI instance posts this registered message to ask the running
                // instance to restore and focus its main window.
                if registered == crate::single_instance::show_window_message() {
                    // SAFETY: `GWLP_USERDATA` holds our `TrayContext` pointer while `hwnd` is alive.
                    let ctx_ptr =
                        unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const TrayContext;
                    if !ctx_ptr.is_null() {
                        // SAFETY: `ctx_ptr` is valid for the lifetime of `hwnd`.
                        let ctx = unsafe { &*ctx_ptr };
                        (ctx.on_action)(TrayAction::OpenWindow);
                    }
                    return 0;
                }
                // SAFETY: Delegates all unhandled messages to Win32 default window procedure.
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
    }

    fn show_tray_menu(hwnd: HWND, labels: &TrayLabels) {
        // SAFETY: Creates a temporary Win32 popup menu destroyed immediately after tracking.
        let menu = unsafe { CreatePopupMenu() };
        if menu.is_null() {
            return;
        }
        let open_w = to_wide(&labels.open_window);
        let stop_w = to_wide(&labels.stop_engine);
        let quit_w = to_wide(&labels.quit);

        // SAFETY: Appends the null-terminated Open Window menu item.
        unsafe {
            AppendMenuW(menu, MF_STRING, CMD_OPEN, open_w.as_ptr());
        }
        // SAFETY: Appends the null-terminated Stop Engine menu item.
        unsafe {
            AppendMenuW(menu, MF_STRING, CMD_STOP_ENGINE, stop_w.as_ptr());
        }
        // SAFETY: Appends a menu separator.
        unsafe {
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        }
        // SAFETY: Appends the null-terminated Quit menu item.
        unsafe {
            AppendMenuW(menu, MF_STRING, CMD_QUIT, quit_w.as_ptr());
        }

        let mut pt = POINT { x: 0, y: 0 };
        // SAFETY: `pt` is a valid stack `POINT`.
        unsafe {
            GetCursorPos(&raw mut pt);
        }
        // SAFETY: Win32 requires foregrounding the owner window so clicking outside dismisses the menu.
        unsafe {
            SetForegroundWindow(hwnd);
        }
        // SAFETY: Displays the popup menu at the cursor position for `hwnd`.
        unsafe {
            TrackPopupMenu(
                menu,
                TPM_LEFTALIGN | TPM_BOTTOMALIGN,
                pt.x,
                pt.y,
                0,
                hwnd,
                std::ptr::null(),
            );
        }
        // SAFETY: Destroys the temporary popup menu created above.
        unsafe {
            DestroyMenu(menu);
        }
    }

    struct EnumState {
        pid: u32,
        visible: bool,
    }

    pub(super) fn set_main_windows_visible_win(visible: bool) {
        let mut state = EnumState {
            pid: std::process::id(),
            visible,
        };
        // SAFETY: `state` lives for the entire synchronous `EnumWindows` call.
        unsafe {
            EnumWindows(Some(enum_proc), (&raw mut state) as LPARAM);
        }
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to the stack `EnumState` passed to `EnumWindows`.
        let state = unsafe { &*(lparam as *const EnumState) };
        let mut win_pid: u32 = 0;
        // SAFETY: Reads the owning PID of `hwnd`.
        unsafe {
            GetWindowThreadProcessId(hwnd, &raw mut win_pid);
        }
        // SAFETY: Verifies `hwnd` is still a valid Win32 window handle.
        let valid_window = unsafe { IsWindow(hwnd) } != 0;
        if win_pid == state.pid && valid_window {
            let mut class_buf = [0u16; 64];
            let buf_cap = i32::try_from(class_buf.len()).unwrap_or(64);
            // SAFETY: Reads the Win32 window class name into `class_buf`.
            let class_len = unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::GetClassNameW(
                    hwnd,
                    class_buf.as_mut_ptr(),
                    buf_cap,
                )
            };
            let class_name = String::from_utf16_lossy(&class_buf[..class_len.max(0) as usize]);
            if class_name == super::TRAY_WINDOW_CLASS {
                return 1;
            }
            // SAFETY: Reads the window style to target only top-level app windows (skipping
            // helper/IME windows that have no caption/border).
            let style = unsafe {
                GetWindowLongPtrW(hwnd, windows_sys::Win32::UI::WindowsAndMessaging::GWL_STYLE)
                    as u32
            };
            let is_app_window =
                (style & windows_sys::Win32::UI::WindowsAndMessaging::WS_CAPTION) != 0;
            if is_app_window {
                if state.visible {
                    // SAFETY: Shows our process's main window.
                    unsafe {
                        ShowWindow(hwnd, SW_SHOW);
                    }
                    // SAFETY: Restores our process's main window if minimized.
                    unsafe {
                        ShowWindow(hwnd, SW_RESTORE);
                    }
                    // SAFETY: Brings our process's main window to the foreground.
                    unsafe {
                        SetForegroundWindow(hwnd);
                    }
                } else {
                    // SAFETY: Hides our process's main window into the system tray.
                    unsafe {
                        ShowWindow(hwnd, SW_HIDE);
                    }
                }
            }
        }
        1
    }

    pub(super) fn set_launch_at_startup_win(enabled: bool) -> Result<(), String> {
        let subkey = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
        let value_name = to_wide("BasaltUI");
        let mut hkey: HKEY = std::ptr::null_mut();

        // SAFETY: Opens HKCU\...\Run with `KEY_SET_VALUE` permission.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                KEY_SET_VALUE,
                &raw mut hkey,
            )
        };
        if status != 0 {
            return Err(format!("RegOpenKeyExW failed with code {status}"));
        }

        let result = if enabled {
            let exe = crate::job::resolve_relaunch_exe()
                .ok_or_else(|| "unable to resolve current executable path".to_owned())?;
            let quoted = format!("\"{}\"", exe.display());
            let data = to_wide(&quoted);
            let byte_len = (data.len() * std::mem::size_of::<u16>()) as u32;
            // SAFETY: Writes a null-terminated UTF-16 `REG_SZ` value to `hkey`.
            let write_status = unsafe {
                RegSetValueExW(
                    hkey,
                    value_name.as_ptr(),
                    0,
                    REG_SZ,
                    data.as_ptr().cast::<u8>(),
                    byte_len,
                )
            };
            if write_status == 0 {
                Ok(())
            } else {
                Err(format!("RegSetValueExW failed with code {write_status}"))
            }
        } else {
            // SAFETY: Deletes `BasaltUI` value from HKCU\...\Run (missing value is ignored).
            let del_status = unsafe { RegDeleteValueW(hkey, value_name.as_ptr()) };
            if del_status == 0 || del_status == 2 {
                Ok(())
            } else {
                Err(format!("RegDeleteValueW failed with code {del_status}"))
            }
        };

        // SAFETY: Always closes the opened registry handle.
        unsafe {
            RegCloseKey(hkey);
        }
        result
    }

    pub(super) fn apply_app_icon_to_main_windows_win() {
        // SAFETY: Passing null returns the module handle for the current executable.
        let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
        // SAFETY: Loads the embedded application icon (`MAKEINTRESOURCEW(1)`).
        let hicon = unsafe { LoadIconW(hinstance, std::ptr::without_provenance(1)) };
        if hicon.is_null() {
            return;
        }
        let icon_lparam = hicon as LPARAM;
        // SAFETY: Enumerates top-level windows and sends `WM_SETICON` to windows owned by this PID.
        unsafe {
            EnumWindows(Some(enum_set_icon_proc), icon_lparam);
        }
    }

    unsafe extern "system" fn enum_set_icon_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let mut pid: u32 = 0;
        // SAFETY: Reads the owning PID of `hwnd`.
        unsafe {
            GetWindowThreadProcessId(hwnd, &raw mut pid);
        }
        if pid == std::process::id() {
            // SAFETY: Sets the small titlebar icon on the window owned by this process.
            unsafe {
                SendMessageW(hwnd, WM_SETICON, ICON_SMALL as WPARAM, lparam);
            }
            // SAFETY: Sets the big taskbar / Alt-Tab icon on the window owned by this process.
            unsafe {
                SendMessageW(hwnd, WM_SETICON, ICON_BIG as WPARAM, lparam);
            }
        }
        1
    }
}
