//! Win32 flyout window lifecycle (RAII `WindowGuard`) and monitor/DPI coordinate helpers.

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, IDC_ARROW, LoadCursorW,
    RegisterClassExW, RegisterWindowMessageW, WNDCLASSEXW, WNDPROC, WS_CLIPCHILDREN,
    WS_CLIPSIBLINGS, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::PCWSTR;

use crate::core::error::{AppError, AppResult};
use crate::platform::theme::{SystemTheme, apply_flyout_dwm};
use crate::platform::win_util::to_wide_null;
use crate::ui::layout::ScreenRect;

const OWNER_WINDOW_CLASS: &str = "ToggleLangOwnerWnd";
const FLYOUT_WINDOW_CLASS: &str = "ToggleLangFlyoutWnd";

struct OwnedHwnd(HWND);

impl Drop for OwnedHwnd {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: Destroying an exclusively owned `HWND`.
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }
}

/// RAII wrapper managing the visible owned flyout popup and its hidden unshown owner window.
///
/// Using an invisible tool-owner window allows the visible flyout to omit `WS_EX_TOOLWINDOW`
/// (while still remaining absent from the Taskbar and `Alt+Tab`), which is required for
/// `win32k` ShellHook and `ctfmon.exe` (`InputSwitch.dll`) to treat the open flyout as an
/// active foreground input client and update the Windows 11 taskbar language indicator live.
pub struct WindowGuard {
    // Invariant: `flyout` MUST drop before `_owner` so the owned popup is destroyed first.
    flyout: OwnedHwnd,
    _owner: OwnedHwnd,
}

impl WindowGuard {
    pub fn create_flyout(theme: SystemTheme, wnd_proc: WNDPROC) -> AppResult<Self> {
        let owner_class = to_wide_null(OWNER_WINDOW_CLASS);
        let flyout_class = to_wide_null(FLYOUT_WINDOW_CLASS);
        let title = to_wide_null("ToggleLang");

        // SAFETY: Registering window classes and creating the hidden owner + topmost owned popup.
        unsafe {
            let hinstance = GetModuleHandleW(None)
                .map_err(|e| AppError::Backend(format!("GetModuleHandleW failed: {e}")))?;

            let owner_wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(owner_wnd_proc),
                hInstance: hinstance.into(),
                lpszClassName: PCWSTR(owner_class.as_ptr()),
                ..Default::default()
            };
            RegisterClassExW(&owner_wc);

            let flyout_wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: wnd_proc,
                hInstance: hinstance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: PCWSTR(flyout_class.as_ptr()),
                ..Default::default()
            };
            RegisterClassExW(&flyout_wc);

            let owner = OwnedHwnd(
                CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    PCWSTR(owner_class.as_ptr()),
                    PCWSTR(title.as_ptr()),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    Some(hinstance.into()),
                    None,
                )
                .map_err(|e| AppError::Backend(format!("CreateWindowExW(owner) failed: {e}")))?,
            );

            let flyout = OwnedHwnd(
                CreateWindowExW(
                    WS_EX_TOPMOST,
                    PCWSTR(flyout_class.as_ptr()),
                    PCWSTR(title.as_ptr()),
                    WS_POPUP | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
                    0,
                    0,
                    348,
                    260,
                    Some(owner.0),
                    None,
                    Some(hinstance.into()),
                    None,
                )
                .map_err(|e| AppError::Backend(format!("CreateWindowExW(flyout) failed: {e}")))?,
            );

            apply_flyout_dwm(flyout.0, theme.app_dark, theme.transparency_enabled);
            Ok(Self {
                flyout,
                _owner: owner,
            })
        }
    }

    pub fn raw(&self) -> HWND {
        self.flyout.0
    }
}

unsafe extern "system" fn owner_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Standard default message processing for the hidden unshown owner window.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

pub fn register_taskbar_created_message() -> u32 {
    let wide = to_wide_null("TaskbarCreated");
    // SAFETY: NUL-terminated UTF-16 message name.
    unsafe { RegisterWindowMessageW(PCWSTR(wide.as_ptr())) }
}

pub fn default_anchor_point() -> POINT {
    let mut pt = POINT::default();
    // SAFETY: Reading monitor work area near primary screen bottom-right as fallback anchor.
    unsafe {
        let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            pt.x = info.rcWork.right - 24;
            pt.y = info.rcWork.bottom;
        }
    }
    pt
}

pub fn monitor_work_area_and_dpi(anchor: POINT) -> (ScreenRect, u32) {
    // SAFETY: Querying monitor work area and effective DPI for the monitor containing `anchor`.
    unsafe {
        let monitor = MonitorFromPoint(anchor, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let work = if GetMonitorInfoW(monitor, &mut info).as_bool() {
            ScreenRect {
                left: info.rcWork.left,
                top: info.rcWork.top,
                right: info.rcWork.right,
                bottom: info.rcWork.bottom,
            }
        } else {
            ScreenRect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            }
        };

        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        let dpi = if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok() {
            dpi_x.max(96)
        } else {
            96
        };
        (work, dpi)
    }
}

pub fn dip_size_to_px(width_dip: f32, height_dip: f32, dpi: u32) -> (u32, u32) {
    let scale = dpi.max(96) as f32 / 96.0;
    (
        (width_dip * scale).round().max(1.0) as u32,
        (height_dip * scale).round().max(1.0) as u32,
    )
}

pub fn px_point_to_dip(x_px: i32, y_px: i32, dpi: u32) -> (f32, f32) {
    let scale = dpi.max(96) as f32 / 96.0;
    (x_px as f32 / scale, y_px as f32 / scale)
}

pub fn lparam_coords(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam.0 & 0xFFFF) as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
    (x, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_dip_and_physical_pixels_at_high_dpi() {
        assert_eq!(dip_size_to_px(348.0, 260.0, 144), (522, 390));
        let (dx, dy) = px_point_to_dip(522, 390, 144);
        assert!((dx - 348.0).abs() < 1e-3 && (dy - 260.0).abs() < 1e-3);
    }

    #[test]
    fn unpacks_signed_negative_lparam_coordinates() {
        let packed = ((-12i16 as u16) as isize) | (((-34i16 as u16) as isize) << 16);
        assert_eq!(lparam_coords(LPARAM(packed)), (-12, -34));
    }
}
