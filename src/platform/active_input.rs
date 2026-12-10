use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ACTIVATE_KEYBOARD_LAYOUT_FLAGS, ActivateKeyboardLayout, GetKeyboardLayout,
    GetKeyboardLayoutList, HKL, KLF_SETFORPROCESS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GUITHREADINFO, GetClassNameW, GetForegroundWindow, GetGUIThreadInfo,
    GetWindowThreadProcessId, HWND_BROADCAST, IsWindow, PostMessageW,
    SPI_GETTHREADLOCALINPUTSETTINGS, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetForegroundWindow,
    SystemParametersInfoW, WM_INPUTLANGCHANGEREQUEST,
};
use windows::core::BOOL;

use crate::platform::win_util::wide_nul_to_string;

/// Returns all `HKL` handles currently loaded in the user session via `GetKeyboardLayoutList`.
///
/// Unlike `ITfInputProcessorProfileMgr::EnumProfiles`, `GetKeyboardLayoutList` reflects layouts
/// newly added by `InstallLayoutOrTip(ILOT_CLEANINSTALL)` immediately (at `t = 0 ms`) even on
/// background threads without a Win32 message loop.
pub fn live_keyboard_layout_list() -> Vec<isize> {
    // SAFETY: Passing `None` queries the number of loaded keyboard layouts in the session.
    let count = unsafe { GetKeyboardLayoutList(None) };
    if count <= 0 {
        return Vec::new();
    }
    let mut buf = vec![HKL::default(); count as usize];
    // SAFETY: `buf` is valid writable storage sized to `count`.
    let written = unsafe { GetKeyboardLayoutList(Some(&mut buf)) };
    if written <= 0 {
        return Vec::new();
    }
    buf.into_iter()
        .take(written as usize)
        .map(|h| h.0 as isize)
        .filter(|&h| h != 0)
        .collect()
}

/// Resolves the concrete input-receiving `HWND` for a top-level window, descending into UWP
/// `Windows.UI.Core.CoreWindow` hosts as well as focused child controls / XAML Islands reported
/// by `GetGUIThreadInfo`.
pub fn resolve_window_input_target(hwnd: HWND) -> Option<HWND> {
    if hwnd.0.is_null() {
        return None;
    }
    // SAFETY: Validating window liveness and querying thread GUI focus state.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return None;
        }
        let base = find_uwp_core_window(hwnd).unwrap_or(hwnd);
        let tid = GetWindowThreadProcessId(base, None);
        if tid != 0 {
            let mut gti = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            if GetGUIThreadInfo(tid, &mut gti).is_ok() {
                if !gti.hwndFocus.0.is_null() && IsWindow(Some(gti.hwndFocus)).as_bool() {
                    return Some(gti.hwndFocus);
                }
                if !gti.hwndActive.0.is_null() && IsWindow(Some(gti.hwndActive)).as_bool() {
                    return Some(gti.hwndActive);
                }
            }
        }
        Some(base)
    }
}

/// Reads the live active `HKL` of a specific window (handling Win32, XAML Islands, and UWP hosts).
pub fn window_hkl(hwnd: Option<HWND>) -> Option<isize> {
    let target = resolve_window_input_target(hwnd?)?;
    // SAFETY: `target` was validated by `resolve_window_input_target`.
    unsafe {
        let tid = GetWindowThreadProcessId(target, None);
        if tid == 0 {
            return None;
        }
        let hkl = GetKeyboardLayout(tid);
        (!hkl.0.is_null()).then_some(hkl.0 as isize)
    }
}

/// Reads the live active `HKL` of the current foreground input thread (`gpqForeground` via
/// `GetGUIThreadInfo(0, ...)`, falling back to `GetForegroundWindow()`).
pub fn foreground_hkl() -> Option<isize> {
    // SAFETY: Passing `idThread = 0` queries the active foreground GUI thread directly in `win32k`.
    unsafe {
        let mut gti = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(0, &mut gti).is_ok() {
            let focused = (!gti.hwndFocus.0.is_null())
                .then_some(gti.hwndFocus)
                .or_else(|| (!gti.hwndActive.0.is_null()).then_some(gti.hwndActive));
            if let Some(hkl) = window_hkl(focused) {
                return Some(hkl);
            }
        }
        let fg = GetForegroundWindow();
        window_hkl((!fg.0.is_null()).then_some(fg))
    }
}

/// Captures the foreground window if it is an external app window (not our own flyout or taskbar/tray).
pub fn capture_external_foreground(own_hwnd: HWND) -> Option<HWND> {
    // SAFETY: Standard Win32 query.
    let fg = unsafe { GetForegroundWindow() };
    if fg.0.is_null() || fg == own_hwnd {
        return None;
    }
    let class_name = window_class_name(fg);
    if is_shell_tray_class(&class_name) {
        return None;
    }
    Some(fg)
}

fn is_shell_tray_class(class_name: &str) -> bool {
    matches!(
        class_name,
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
            | "TopLevelWindowForOverflowXamlIsland"
            | "TaskListThumbnailWnd"
    )
}

/// Returns `true` when Windows "Let me use a different input method for each app window" is on.
pub fn is_per_window_input_enabled() -> bool {
    let mut enabled = BOOL(0);
    // SAFETY: `enabled` is valid writable `BOOL` storage for `SPI_GETTHREADLOCALINPUTSETTINGS`.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETTHREADLOCALINPUTSETTINGS,
            0,
            Some((&raw mut enabled).cast::<core::ffi::c_void>()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    ok.is_ok() && enabled.as_bool()
}

/// Synchronously switches the keyboard layout of the calling thread (or entire process when
/// `for_process` is `true`).
pub fn activate_current_thread_hkl(hkl: Option<isize>, for_process: bool) {
    let Some(hkl_val) = hkl.filter(|&v| v != 0) else {
        return;
    };
    let flags = if for_process {
        KLF_SETFORPROCESS
    } else {
        ACTIVATE_KEYBOARD_LAYOUT_FLAGS(0)
    };
    // SAFETY: Best-effort activation of a live HKL on the calling thread/process.
    unsafe {
        let _ = ActivateKeyboardLayout(HKL(hkl_val as *mut core::ffi::c_void), flags);
    }
}

/// Posts `WM_INPUTLANGCHANGEREQUEST` to `hwnd` (and its focused child / UWP `CoreWindow`) without changing focus.
pub fn post_window_layout_change(hwnd: Option<HWND>, hkl: Option<isize>) {
    let Some(hwnd) = hwnd.filter(|h| !h.0.is_null()) else {
        return;
    };
    let Some(hkl_val) = hkl.filter(|&v| v != 0) else {
        return;
    };
    let Some(target) = resolve_window_input_target(hwnd) else {
        return;
    };
    // SAFETY: `target` was validated by `resolve_window_input_target`; `PostMessageW` is asynchronous.
    unsafe {
        let _ = PostMessageW(
            Some(target),
            WM_INPUTLANGCHANGEREQUEST,
            WPARAM(0),
            LPARAM(hkl_val),
        );
        if target != hwnd && IsWindow(Some(hwnd)).as_bool() {
            let _ = PostMessageW(
                Some(hwnd),
                WM_INPUTLANGCHANGEREQUEST,
                WPARAM(0),
                LPARAM(hkl_val),
            );
        }
    }
}

/// Propagates a keyboard layout switch across Windows 11 without changing window focus:
/// - In Global Input Mode (default), asynchronously broadcasts `WM_INPUTLANGCHANGEREQUEST` to all
///   top-level windows (updating the taskbar indicator, desktop, and all apps) plus any focused
///   child / UWP `CoreWindow` inside `target_hwnd` (which `HWND_BROADCAST` does not reach directly).
/// - In Per-Window Input Mode, targets only `own_hwnd` (if visible) and `target_hwnd`.
pub fn propagate_layout_change(
    own_hwnd: Option<HWND>,
    target_hwnd: Option<HWND>,
    hkl: Option<isize>,
) {
    let Some(hkl_val) = hkl.filter(|&v| v != 0) else {
        return;
    };

    if is_per_window_input_enabled() {
        post_window_layout_change(own_hwnd, Some(hkl_val));
        if target_hwnd != own_hwnd {
            post_window_layout_change(target_hwnd, Some(hkl_val));
        }
        return;
    }

    // Global Input Mode: notify all top-level windows asynchronously (never blocks hung windows).
    // SAFETY: `PostMessageW` with `HWND_BROADCAST` is non-blocking and safe for `WM_INPUTLANGCHANGEREQUEST`.
    unsafe {
        let _ = PostMessageW(
            Some(HWND_BROADCAST),
            WM_INPUTLANGCHANGEREQUEST,
            WPARAM(0),
            LPARAM(hkl_val),
        );
    }

    // `HWND_BROADCAST` only targets top-level windows, so also notify any focused child / UWP `CoreWindow`.
    if let Some(hwnd) = target_hwnd.filter(|h| !h.0.is_null())
        && let Some(inner) = resolve_window_input_target(hwnd)
        && inner != hwnd
    {
        // SAFETY: `inner` was validated by `resolve_window_input_target`.
        unsafe {
            let _ = PostMessageW(
                Some(inner),
                WM_INPUTLANGCHANGEREQUEST,
                WPARAM(0),
                LPARAM(hkl_val),
            );
        }
    }
}

/// Propagates a layout change for CLI invocations without stealing window focus.
pub fn post_foreground_layout_change(hkl: Option<isize>) {
    // SAFETY: `GetForegroundWindow` returns NULL when no foreground window exists.
    let fg = unsafe { GetForegroundWindow() };
    let target = (!fg.0.is_null()).then_some(fg);
    propagate_layout_change(None, target, hkl);
}

/// Best-effort focus restoration to `prev_foreground` if the window is still alive.
pub fn restore_foreground_window(prev_foreground: Option<HWND>) -> Option<HWND> {
    let hwnd = prev_foreground.filter(|h| !h.0.is_null())?;
    // SAFETY: Validate window liveness before restoring foreground focus.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return None;
        }
        let _ = SetForegroundWindow(hwnd);
    }
    Some(hwnd)
}

/// Restores focus to `prev_foreground` and propagates an immediate keyboard layout switch.
pub fn notify_window_layout_change(prev_foreground: Option<HWND>, hkl: Option<isize>) {
    let target = restore_foreground_window(prev_foreground);
    propagate_layout_change(None, target, hkl);
}

fn find_uwp_core_window(parent: HWND) -> Option<HWND> {
    if window_class_name(parent) != "ApplicationFrameWindow" {
        return None;
    }

    struct SearchState {
        found: HWND,
    }

    unsafe extern "system" fn enum_proc(child: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to `SearchState` on the caller's stack for the duration of `EnumChildWindows`.
        let state = unsafe { &mut *(lparam.0 as *mut SearchState) };
        if window_class_name(child) == "Windows.UI.Core.CoreWindow" {
            state.found = child;
            return BOOL(0);
        }
        BOOL(1)
    }

    let mut state = SearchState {
        found: HWND::default(),
    };
    // SAFETY: `state` lives until `EnumChildWindows` returns.
    unsafe {
        let _ = EnumChildWindows(
            Some(parent),
            Some(enum_proc),
            LPARAM((&raw mut state) as isize),
        );
    }
    (!state.found.0.is_null()).then_some(state.found)
}

fn window_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    // SAFETY: `buf` is valid writable UTF-16 storage.
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    wide_nul_to_string(&buf[..len as usize])
}

#[cfg(test)]
mod tests {
    use super::is_shell_tray_class;

    #[test]
    fn filters_windows_11_taskbar_and_tray_overflow_classes() {
        assert!(is_shell_tray_class("Shell_TrayWnd"));
        assert!(is_shell_tray_class("Shell_SecondaryTrayWnd"));
        assert!(is_shell_tray_class("NotifyIconOverflowWindow"));
        assert!(is_shell_tray_class("TopLevelWindowForOverflowXamlIsland"));
        assert!(!is_shell_tray_class("Chrome_WidgetWin_1"));
        assert!(!is_shell_tray_class("Notepad"));
    }
}
