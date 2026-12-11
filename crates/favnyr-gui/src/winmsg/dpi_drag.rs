//! Apply the Windows 11 DPI placement during a native window drag. Winit
//! 0.30.13 otherwise adjusts it toward the monitor the window is leaving.
//! Remove this when Slint uses a winit release with the fix for winit#4600.

use super::imp::{DefSubclassProc, Hwnd};
use std::{cell::Cell, sync::OnceLock};
use windows::Win32::Foundation::RECT;
use windows::Win32::UI::WindowsAndMessaging::{
    SET_WINDOW_POS_FLAGS, SWP_NOACTIVATE, SWP_NOZORDER, WINDOWPOS, WM_DPICHANGED, WM_ENTERSIZEMOVE,
    WM_EXITSIZEMOVE, WM_WINDOWPOSCHANGING,
};

const DPI_PLACEMENT_FLAGS: SET_WINDOW_POS_FLAGS =
    SET_WINDOW_POS_FLAGS(SWP_NOZORDER.0 | SWP_NOACTIVATE.0);

thread_local! {
    static IN_SIZE_MOVE: Cell<bool> = const { Cell::new(false) };
    static SUGGESTED_PLACEMENT: Cell<Option<(Hwnd, RECT)>> = const { Cell::new(None) };
}

#[repr(C)]
struct OsVersionInfo {
    size: u32,
    major: u32,
    minor: u32,
    build: u32,
    platform: u32,
    service_pack: [u16; 128],
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn RtlGetVersion(version: *mut OsVersionInfo) -> i32;
}

fn windows_11_or_newer() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let mut version = OsVersionInfo {
            size: std::mem::size_of::<OsVersionInfo>() as u32,
            major: 0,
            minor: 0,
            build: 0,
            platform: 0,
            service_pack: [0; 128],
        };
        (unsafe { RtlGetVersion(&mut version) }) == 0
            && (version.major > 10 || (version.major == 10 && version.build >= 22000))
    })
}

pub(super) unsafe fn on_message(
    hwnd: Hwnd,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> Option<isize> {
    match msg {
        WM_ENTERSIZEMOVE => IN_SIZE_MOVE.set(true),
        WM_EXITSIZEMOVE => IN_SIZE_MOVE.set(false),
        WM_DPICHANGED if lparam != 0 && IN_SIZE_MOVE.get() && windows_11_or_newer() => {
            let rect = unsafe { *(lparam as *const RECT) };
            return Some(SUGGESTED_PLACEMENT.with(|suggested| {
                let previous = suggested.replace(Some((hwnd, rect)));
                // Winit still dispatches its scale event and updates its own DPI state.
                let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
                suggested.set(previous);
                result
            }));
        }
        WM_WINDOWPOSCHANGING if lparam != 0 && IN_SIZE_MOVE.get() => {
            if let Some((target, rect)) = SUGGESTED_PLACEMENT.get()
                && target == hwnd
            {
                let pos = unsafe { &mut *(lparam as *mut WINDOWPOS) };
                // Match winit's SetWindowPos inside WM_DPICHANGED. Frame and
                // style changes in the same call use other flags.
                if pos.flags == DPI_PLACEMENT_FLAGS {
                    SUGGESTED_PLACEMENT.set(None);
                    pos.x = rect.left;
                    pos.y = rect.top;
                    pos.cx = rect.right - rect.left;
                    pos.cy = rect.bottom - rect.top;
                }
            }
        }
        _ => {}
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, GetWindowRect, SendMessageW, SetWindowPos, WINDOW_EX_STYLE,
        WS_POPUP,
    };
    use windows::core::w;

    const ADJUSTED: RECT = RECT {
        left: 50,
        top: 50,
        right: 550,
        bottom: 400,
    };
    const SUGGESTED: RECT = RECT {
        left: 600,
        top: 100,
        right: 1000,
        bottom: 380,
    };

    unsafe extern "system" fn backend(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _: usize,
        _: usize,
    ) -> LRESULT {
        if msg == WM_DPICHANGED {
            // Stand in for winit's placement of an adjusted rectangle.
            let _ = unsafe {
                SetWindowPos(
                    hwnd,
                    None,
                    ADJUSTED.left,
                    ADJUSTED.top,
                    ADJUSTED.right - ADJUSTED.left,
                    ADJUSTED.bottom - ADJUSTED.top,
                    DPI_PLACEMENT_FLAGS,
                )
            };
            return LRESULT(0);
        }
        unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
    }

    unsafe extern "system" fn drag_workaround(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _: usize,
        _: usize,
    ) -> LRESULT {
        unsafe { on_message(hwnd.0 as isize, msg, wparam.0, lparam.0) }
            .map(LRESULT)
            .unwrap_or_else(|| unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) })
    }

    #[test]
    fn native_dpi_placement_uses_the_system_rectangle_during_a_drag() {
        unsafe {
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                200,
                100,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            assert!(SetWindowSubclass(hwnd, Some(backend), 1, 0).as_bool());
            assert!(SetWindowSubclass(hwnd, Some(drag_workaround), 2, 0).as_bool());
            let change_dpi = || {
                SendMessageW(
                    hwnd,
                    WM_DPICHANGED,
                    None,
                    Some(LPARAM((&SUGGESTED as *const RECT) as isize)),
                );
                let mut rect = RECT::default();
                GetWindowRect(hwnd, &mut rect).unwrap();
                rect
            };
            let before = change_dpi();
            SendMessageW(hwnd, WM_ENTERSIZEMOVE, None, None);
            let during = change_dpi();
            SendMessageW(hwnd, WM_EXITSIZEMOVE, None, None);
            let after = change_dpi();
            DestroyWindow(hwnd).unwrap();
            assert_eq!(before, ADJUSTED);
            assert_eq!(
                during,
                if windows_11_or_newer() {
                    SUGGESTED
                } else {
                    ADJUSTED
                }
            );
            assert_eq!(after, ADJUSTED);
        }
    }
}
