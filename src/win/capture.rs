//! Screenshots with GDI: the monitor under the pointer, or (private mode) one
//! window. OpenDive's own overlay excludes itself from capture.

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors, GdiFlush, GetDC, GetMonitorInfoW,
    HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    ReleaseDC, SRCCOPY, SelectObject,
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

/// Reused GDI objects for screenshots: one memory DC and one top-down 32-bit
/// DIB section whose pixels are read in place. A frame costs one BitBlt and
/// no allocation, where a fresh bitmap, a GetDIBits copy and a new buffer per
/// frame cost about twice as much at 1080p. Rebuilt only when the size changes;
/// `free` gives the memory back between tasks.
pub struct Grabber {
    mem: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    w: i32,
    h: i32,
}

// The memory DC and DIB section belong to no window or thread; the owner
// (one `WinComputer`) uses them from one thread at a time.
unsafe impl Send for Grabber {}

impl Default for Grabber {
    fn default() -> Self {
        Grabber {
            mem: HDC::default(),
            bmp: HBITMAP::default(),
            old: HGDIOBJ::default(),
            bits: std::ptr::null_mut(),
            w: 0,
            h: 0,
        }
    }
}

impl Grabber {
    fn ensure(&mut self, w: i32, h: i32) -> Result<(), String> {
        if w <= 0 || h <= 0 {
            return Err("empty capture rectangle".into());
        }
        if (w, h) == (self.w, self.h) && !self.bits.is_null() {
            return Ok(());
        }
        self.free();
        let info = BITMAPINFO {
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
        unsafe {
            let mem = CreateCompatibleDC(None);
            if mem.is_invalid() {
                return Err("no memory device context".into());
            }
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let bmp = match CreateDIBSection(Some(mem), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(b) if !bits.is_null() => b,
                Ok(b) => {
                    let _ = DeleteObject(b.into());
                    let _ = DeleteDC(mem);
                    return Err("CreateDIBSection gave no pixels".into());
                }
                Err(e) => {
                    let _ = DeleteDC(mem);
                    return Err(format!("CreateDIBSection failed: {e}"));
                }
            };
            self.old = SelectObject(mem, bmp.into());
            self.mem = mem;
            self.bmp = bmp;
            self.bits = bits as *mut u8;
            self.w = w;
            self.h = h;
        }
        Ok(())
    }

    /// Give the bitmap and DC back (the next grab makes new ones).
    pub fn free(&mut self) {
        if self.mem.is_invalid() {
            return;
        }
        unsafe {
            SelectObject(self.mem, self.old);
            let _ = DeleteObject(self.bmp.into());
            let _ = DeleteDC(self.mem);
        }
        // Field by field: assigning a new Grabber would drop (and free) this one again.
        self.mem = HDC::default();
        self.bmp = HBITMAP::default();
        self.old = HGDIOBJ::default();
        self.bits = std::ptr::null_mut();
        (self.w, self.h) = (0, 0);
    }

    fn pixels(&self) -> &[u8] {
        // SAFETY: `bits` points at the DIB section's w*h*4 bytes while it lives,
        // and GdiFlush has run, so GDI is done writing.
        unsafe { std::slice::from_raw_parts(self.bits, self.w as usize * self.h as usize * 4) }
    }

    /// Copy a screen rectangle (physical pixels); BGRA rows, top to bottom.
    pub fn grab(&mut self, rect: [i32; 4]) -> Result<&[u8], String> {
        let [x, y, w, h] = rect;
        self.ensure(w, h)?;
        unsafe {
            let screen = GetDC(None);
            if screen.is_invalid() {
                return Err("no screen device context".into());
            }
            let ok = BitBlt(
                self.mem,
                0,
                0,
                w,
                h,
                Some(screen),
                x,
                y,
                SRCCOPY | CAPTUREBLT,
            );
            ReleaseDC(None, screen);
            ok.map_err(|e| format!("BitBlt failed: {e}"))?;
            let _ = GdiFlush();
        }
        Ok(self.pixels())
    }

    /// PrintWindow into the bitmap (a `w`x`h` window, borders included).
    fn print_window(&mut self, hwnd: HWND, w: i32, h: i32) -> Result<&[u8], String> {
        self.ensure(w, h)?;
        unsafe {
            // PW_RENDERFULLCONTENT (2) captures DirectComposition content such as browsers.
            if !PrintWindow(hwnd, self.mem, PRINT_WINDOW_FLAGS(2)).as_bool() {
                return Err("PrintWindow failed".into());
            }
            let _ = GdiFlush();
        }
        Ok(self.pixels())
    }
}

impl Drop for Grabber {
    fn drop(&mut self) {
        self.free();
    }
}

/// BGRA rows (what GDI gives) to RGB, in one pass into one allocation.
pub fn bgra_to_rgb(bgra: &[u8], width: usize, height: usize) -> Rgb {
    let mut out = Rgb::default();
    bgra_into(&mut out, bgra, width, height);
    out
}

/// `bgra_to_rgb` into an existing image, reusing its buffer (no fresh 6 MB
/// allocation and page faults per 1080p frame).
pub fn bgra_into(out: &mut Rgb, bgra: &[u8], width: usize, height: usize) {
    let n = width * height;
    out.width = width;
    out.height = height;
    out.data.resize(n * 3, 0);
    for (o, px) in out
        .data
        .chunks_exact_mut(3)
        .zip(bgra.chunks_exact(4).take(n))
    {
        o[0] = px[2];
        o[1] = px[1];
        o[2] = px[0];
    }
}

/// Source pixel ranges of each output cell, exactly as `image::resize` takes them.
fn cell_ranges(src: usize, out: usize) -> Vec<(usize, usize)> {
    let s = src as f64 / out as f64;
    (0..out)
        .map(|o| {
            let a = (o as f64 * s) as usize;
            let b = (((o + 1) as f64 * s).ceil() as usize).clamp(a + 1, src);
            (a.min(src - 1), b)
        })
        .collect()
}

/// `image::thumbnail` computed straight from BGRA rows, with integer sums and
/// no full-size RGB copy: the same bytes, a fraction of the time, so a
/// settling poll costs about one BitBlt.
pub fn bgra_thumb(bgra: &[u8], width: usize, height: usize) -> Vec<u8> {
    let (tw, th) = crate::image::THUMB;
    if width == 0 || height == 0 || bgra.len() < width * height * 4 {
        return vec![0; tw * th];
    }
    if (width, height) == (tw, th) {
        return bgra
            .chunks_exact(4)
            .take(tw * th)
            .map(|p| gray(p[2] as u32, p[1] as u32, p[0] as u32))
            .collect();
    }
    let xs = cell_ranges(width, tw);
    let ys = cell_ranges(height, th);
    let mut out = Vec::with_capacity(tw * th);
    let mut acc = vec![[0u32; 3]; tw];
    for &(y0, y1) in &ys {
        acc.iter_mut().for_each(|a| *a = [0; 3]);
        for y in y0..y1 {
            let row = &bgra[y * width * 4..(y + 1) * width * 4];
            for (a, &(x0, x1)) in acc.iter_mut().zip(&xs) {
                for px in row[x0 * 4..x1 * 4].chunks_exact(4) {
                    a[0] += px[2] as u32;
                    a[1] += px[1] as u32;
                    a[2] += px[0] as u32;
                }
            }
        }
        for (a, &(x0, x1)) in acc.iter().zip(&xs) {
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            out.push(gray(a[0] / n, a[1] / n, a[2] / n));
        }
    }
    out
}

fn gray(r: u32, g: u32, b: u32) -> u8 {
    ((r * 299 + g * 587 + b * 114) / 1000) as u8
}

/// A cell of two thumbnails counts as changed above this many gray levels: a
/// blinking caret touches one or two cells, a typed word several.
pub const CELL_DELTA: u8 = 10;

/// How far apart two thumbnails are: the mean difference (as
/// `image::diff_score`) and how many cells moved more than `CELL_DELTA`.
pub fn thumb_delta(a: &[u8], b: &[u8]) -> (f64, usize) {
    if a.len() != b.len() || a.is_empty() {
        return (255.0, a.len().max(b.len()));
    }
    let mut sum = 0u64;
    let mut cells = 0usize;
    for (x, y) in a.iter().zip(b) {
        let d = x.abs_diff(*y);
        sum += d as u64;
        if d > CELL_DELTA {
            cells += 1;
        }
    }
    (sum as f64 / a.len() as f64, cells)
}

/// Copy a screen rectangle (physical pixels).
pub fn grab(rect: [i32; 4]) -> Result<Rgb, String> {
    let mut g = Grabber::default();
    let px = g.grab(rect)?;
    Ok(bgra_to_rgb(px, rect[2] as usize, rect[3] as usize))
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
    grab_window_with(&mut Grabber::default(), hwnd)
}

/// `grab_window` reusing a `Grabber`'s bitmap.
pub fn grab_window_with(g: &mut Grabber, hwnd: HWND) -> Result<(Rgb, [i32; 4]), String> {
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
    let px = g.print_window(hwnd, fw, fh)?;
    // Crop the invisible border so frame pixels map onto the visible window,
    // converting only the visible rows.
    let (dx, dy) = (
        ((rect[0] - full.left).max(0) as usize).min(fw as usize),
        ((rect[1] - full.top).max(0) as usize).min(fh as usize),
    );
    let w = (rect[2] as usize).min(fw as usize - dx);
    let h = (rect[3] as usize).min(fh as usize - dy);
    let mut out = Rgb::new(w, h);
    for row in 0..h {
        let src = &px[((dy + row) * fw as usize + dx) * 4..][..w * 4];
        for (o, p) in out.data[row * w * 3..(row + 1) * w * 3]
            .chunks_exact_mut(3)
            .zip(src.chunks_exact(4))
        {
            o[0] = p[2];
            o[1] = p[1];
            o[2] = p[0];
        }
    }
    Ok((out, rect))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::thumbnail;

    fn noise(w: usize, h: usize, seed: u64) -> Vec<u8> {
        let mut s = seed | 1;
        (0..w * h * 4)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                (s >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn bgra_paths_match_the_rgb_paths() {
        for (w, h) in [
            (1920, 1080),
            (1366, 768),
            (97, 61),
            (96, 60),
            (50, 30),
            (1, 1),
        ] {
            let px = noise(w, h, (w * h) as u64);
            let rgb = Rgb::from_bgra(w, h, &px);
            assert_eq!(bgra_to_rgb(&px, w, h).data, rgb.data, "{w}x{h}");
            assert_eq!(bgra_thumb(&px, w, h), thumbnail(&rgb), "{w}x{h}");
        }
        // A reused buffer of another size gives the same image.
        let mut out = bgra_to_rgb(&noise(200, 100, 3), 200, 100);
        let px = noise(64, 32, 5);
        bgra_into(&mut out, &px, 64, 32);
        assert_eq!(out.data, Rgb::from_bgra(64, 32, &px).data);
    }

    #[test]
    fn thumb_delta_counts_moved_cells() {
        let a = vec![100u8; 96 * 60];
        let mut b = a.clone();
        assert_eq!(thumb_delta(&a, &b), (0.0, 0));
        b[0] = 100 + CELL_DELTA; // at the limit: not moved
        b[1] = 130;
        b[2] = 60;
        let (mean, cells) = thumb_delta(&a, &b);
        assert_eq!(cells, 2);
        assert!((mean - (10.0 + 30.0 + 40.0) / (96.0 * 60.0)).abs() < 1e-9);
        assert_eq!(thumb_delta(&a, &b[1..]).0, 255.0);
    }
}
