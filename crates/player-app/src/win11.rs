//! Windows 11 native integration: DWM Mica/Acrylic/Tabbed backdrop,
//! dark titlebar, rounded corners, display-sleep inhibition, and DXGI HDR check.

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMSBT_AUTO, DWMSBT_MAINWINDOW, DWMSBT_NONE,
    DWMSBT_TABBEDWINDOW, DWMSBT_TRANSIENTWINDOW, DWMWCP_DEFAULT, DWMWCP_DONOTROUND, DWMWCP_ROUND,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput6};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};
use windows::Win32::UI::WindowsAndMessaging::{
    LoadImageW, SendMessageW, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED,
    WM_SETICON,
};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

pub fn hwnd_of(window: &Window) -> Option<HWND> {
    let h = window.window_handle().ok()?;
    match h.as_raw() {
        RawWindowHandle::Win32(w) => Some(HWND(w.hwnd.get() as *mut std::ffi::c_void)),
        _ => None,
    }
}

pub fn apply_dwm(window: &Window, backdrop: &str, dark_mode: bool, rounded: bool) {
    let Some(hwnd) = hwnd_of(window) else { return };
    unsafe {
        let dark: i32 = i32::from(dark_mode);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const _ as _,
            std::mem::size_of::<i32>() as u32,
        );

        let sb = match backdrop.to_ascii_lowercase().as_str() {
            "mica" => DWMSBT_MAINWINDOW,
            "acrylic" => DWMSBT_TRANSIENTWINDOW,
            "tabbed" => DWMSBT_TABBEDWINDOW,
            "none" => DWMSBT_NONE,
            _ => DWMSBT_AUTO,
        };
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &sb as *const _ as _,
            std::mem::size_of_val(&sb) as u32,
        );

        let corner = if rounded { DWMWCP_ROUND } else { DWMWCP_DONOTROUND };
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as _,
            std::mem::size_of_val(&corner) as u32,
        );

        // Apply embedded .exe resource icon (winresource assigns id 1) to titlebar & taskbar.
        if let Ok(hmod) = GetModuleHandleW(None) {
            #[allow(clippy::manual_dangling_ptr)]
            if let Ok(hicon) = LoadImageW(
                hmod,
                PCWSTR(1 as *const u16),
                IMAGE_ICON,
                0,
                0,
                LR_DEFAULTSIZE | LR_SHARED,
            ) {
                SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_BIG as usize), LPARAM(hicon.0 as isize));
                SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_SMALL as usize), LPARAM(hicon.0 as isize));
            }
        }
    }
    let _ = DWMWCP_DEFAULT;
}

/// Prevent Windows from turning off the display while video is playing.
pub fn inhibit_sleep(playing: bool) {
    unsafe {
        if playing {
            SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
        } else {
            SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}

/// Returns true if any active DXGI output has HDR (BT.2020 PQ) enabled.
pub fn monitor_supports_hdr() -> bool {
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return false;
        };
        let mut ai = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(ai) {
            let mut oi = 0u32;
            while let Ok(output) = adapter.EnumOutputs(oi) {
                if let Ok(out6) = windows::core::Interface::cast::<IDXGIOutput6>(&output) {
                    if let Ok(desc) = out6.GetDesc1() {
                        if desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
                            return true;
                        }
                    }
                }
                oi += 1;
            }
            ai += 1;
        }
        false
    }
}
