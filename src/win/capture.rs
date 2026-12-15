//! Screenshots with GDI: the monitor under the pointer, or (private mode) one
//! window. OpenDive's own overlay excludes itself from capture.

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleBitmap,
    CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors, GetDC,
    GetDIBits, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromPoint, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, IsIconic, IsWindow};
use windows::core::BOOL;

use crate::image::Rgb;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Monitor {
    pub index: usize,
    pub rect: [i32; 4],
    pub primary: bool,
}

pub fn cursor() -> Option<(i32, i32)> {
    let mut p = POINT::default();
    unsafe { GetCursorPos(&mut p).ok()? };
    Some((p.x, p.y))
}

unsafe extern "system" fn collect(m: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
    let list = unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) };
    list.push(m);
    BOOL(1)
}

pub fn monitors() -> Vec<Monitor> {
    let mut handles: Vec<HMONITOR> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut handles as *mut _ as isize),
        );
    }
    handles
        .iter()
        .enumerate()
        .filter_map(|(i, &h)| {
            let mut mi = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !unsafe { GetMonitorInfoW(h, &mut mi) }.as_bool() {
                return None;
            }
            let r = mi.rcMonitor;
            Some(Monitor {
                index: i,
                rect: [r.left, r.top, r.right - r.left, r.bottom - r.top],
                primary: mi.dwFlags & 1 == 1,
            })
        })
        .collect()
}

/// The monitor under the pointer.
pub fn current_monitor() -> Monitor {
    let (x, y) = cursor().unwrap_or((0, 0));
    let h = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
    let mut mi = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        let _ = GetMonitorInfoW(h, &mut mi);
    }
    let r = mi.rcMonitor;
    let rect = [r.left, r.top, r.right - r.left, r.bottom - r.top];
    let index = monitors()
        .iter()
        .find(|m| m.rect == rect)
        .map(|m| m.index)
        .unwrap_or(0);
    Monitor {
        index,
        rect,
        primary: mi.dwFlags & 1 == 1,
    }
}

fn read_bitmap(
    mem: HDC,
    bmp: windows::Win32::Graphics::Gdi::HBITMAP,
    w: i32,
    h: i32,
) -> Result<Rgb, String> {
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down rows
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let lines = unsafe {
        GetDIBits(
            mem,
            bmp,
            0,
            h as u32,
            Some(buf.as_mut_ptr() as *mut _),
            &mut info,
            DIB_RGB_COLORS,
        )
    };
    if lines != h {
        return Err("GetDIBits failed".into());
    }
    Ok(Rgb::from_bgra(w as usize, h as usize, &buf))
}

/// Copy a screen rectangle (physical pixels).
pub fn grab(rect: [i32; 4]) -> Result<Rgb, String> {
    let [x, y, w, h] = rect;
    if w <= 0 || h <= 0 {
        return Err("empty capture rectangle".into());
    }
    unsafe {
        let screen = GetDC(None);
        if screen.is_invalid() {
            return Err("no screen device context".into());
        }
        let mem = CreateCompatibleDC(Some(screen));
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(mem, bmp.into());
        let ok = BitBlt(mem, 0, 0, w, h, Some(screen), x, y, SRCCOPY | CAPTUREBLT);
        let out = match ok {
            Ok(()) => read_bitmap(mem, bmp, w, h),
            Err(e) => Err(format!("BitBlt failed: {e}")),
        };
        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        out
    }
}

/// A window's visible bounds (without the invisible resize border).
pub fn window_rect(hwnd: HWND) -> Option<[i32; 4]> {
    let mut r = RECT::default();
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut r as *mut _ as *mut _,
            size_of::<RECT>() as u32,
        )
        .ok()?
    };
    let rect = [r.left, r.top, r.right - r.left, r.bottom - r.top];
    (rect[2] > 0 && rect[3] > 0).then_some(rect)
}

/// Private mode: only this window, even when covered. Returns the image and
/// its screen rectangle.
pub fn grab_window(hwnd: HWND) -> Result<(Rgb, [i32; 4]), String> {
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return Err("the private-mode window was closed".into());
        }
        if IsIconic(hwnd).as_bool() {
            return Err("the private-mode window is minimized".into());
        }
    }
    let rect = window_rect(hwnd).ok_or("window has no size")?;
    let mut full = windows::Win32::Foundation::RECT::default();
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut full);
    }
    let (fw, fh) = (full.right - full.left, full.bottom - full.top);
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bmp = CreateCompatibleBitmap(screen, fw, fh);
        let old = SelectObject(mem, bmp.into());
        // PW_RENDERFULLCONTENT (2) captures DirectComposition content such as browsers.
        let ok = PrintWindow(hwnd, mem, PRINT_WINDOW_FLAGS(2)).as_bool();
        let out = if ok {
            read_bitmap(mem, bmp, fw, fh)
        } else {
            Err("PrintWindow failed".into())
        };
        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        let img = out?;
        // Crop the invisible border so frame pixels map onto the visible window.
        let (dx, dy) = (
            (rect[0] - full.left).max(0) as usize,
            (rect[1] - full.top).max(0) as usize,
        );
        Ok((img.crop(dx, dy, rect[2] as usize, rect[3] as usize), rect))
    }
}
