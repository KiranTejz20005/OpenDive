//! GDI helpers for OpenDive's own windows: the bundled Geist font, owned GDI
//! objects that delete themselves, the system light/dark setting, per-monitor
//! DPI and work areas, rounded panels and text.

use std::sync::OnceLock;

use windows::Win32::Foundation::{COLORREF, ERROR_SUCCESS, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    AddFontMemResourceEx, BS_SOLID, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW,
    CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH, DRAW_TEXT_FORMAT, DT_CALCRECT, DT_NOPREFIX,
    DeleteObject, DrawTextW, ExtCreatePen, FF_SWISS, GetMonitorInfoW, GetStockObject,
    GetTextMetricsW, HDC, HGDIOBJ, LOGBRUSH, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
    MONITORINFO, MonitorFromPoint, NULL_BRUSH, OUT_TT_PRECIS, PS_ENDCAP_ROUND, PS_GEOMETRIC,
    PS_JOIN_ROUND, PS_SOLID, RoundRect, SelectObject, SetBkMode, SetTextColor, TEXTMETRICW,
    TRANSPARENT,
};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForSystem, MDT_EFFECTIVE_DPI};
use windows::core::w;

use crate::theme::Rgb;

// Geist (SIL Open Font License 1.1, see assets/fonts/OFL.txt). GDI reads TTF,
// not woff2. Only two weights, about 250 KB.
static GEIST_REGULAR: &[u8] = include_bytes!("../../assets/fonts/Geist-Regular.ttf");
static GEIST_MEDIUM: &[u8] = include_bytes!("../../assets/fonts/Geist-Medium.ttf");

static LOADED: OnceLock<[bool; 2]> = OnceLock::new();

fn add_font(data: &'static [u8]) -> bool {
    let mut n = 0u32;
    // Private to this process: other apps never see it, and it is gone when
    // OpenDive exits. The bytes are static, so they outlive the font.
    let h = unsafe {
        AddFontMemResourceEx(
            data.as_ptr().cast(),
            data.len() as u32,
            None,
            &mut n as *mut u32,
        )
    };
    !h.is_invalid() && n > 0
}

/// Load the bundled Geist once. [regular, medium]: false where it failed.
pub fn load_fonts() -> [bool; 2] {
    *LOADED.get_or_init(|| [add_font(GEIST_REGULAR), add_font(GEIST_MEDIUM)])
}

/// A GDI object (font, pen, brush) that is deleted when dropped. Drop it
/// only after it is selected out of every DC (see [`Selected`]).
pub struct Obj(pub HGDIOBJ);

impl Drop for Obj {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DeleteObject(self.0);
            }
        }
    }
}

/// An object selected into a DC; the previous one is selected back on drop.
pub struct Selected {
    hdc: HDC,
    old: HGDIOBJ,
}

impl Drop for Selected {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.hdc, self.old);
        }
    }
}

pub fn select(hdc: HDC, obj: HGDIOBJ) -> Selected {
    let old = unsafe { SelectObject(hdc, obj) };
    Selected { hdc, old }
}

#[derive(Debug, Clone, Copy)]
pub enum Weight {
    Regular,
    Medium,
}

/// A font `px` pixels per em. Geist when it loaded and `geist` is set
/// (see `theme::geist_covers`), otherwise Segoe UI.
pub fn font(px: i32, weight: Weight, geist: bool) -> Obj {
    let loaded = load_fonts();
    // GDI knows the static weights by their legacy family names: the Medium
    // file is the family "Geist Medium", not a weight of "Geist".
    let (face, w) = match weight {
        Weight::Regular if geist && loaded[0] => (w!("Geist"), 400),
        Weight::Medium if geist && loaded[1] => (w!("Geist Medium"), 500),
        Weight::Regular => (w!("Segoe UI"), 400),
        Weight::Medium => (w!("Segoe UI"), 600),
    };
    let f = unsafe {
        CreateFontW(
            -px.max(1),
            0,
            0,
            0,
            w,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_TT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            face,
        )
    };
    Obj(f.into())
}

pub fn brush(c: Rgb) -> Obj {
    Obj(unsafe { CreateSolidBrush(COLORREF(c.colorref())) }.into())
}

/// A solid pen with round caps and joins.
pub fn pen(width: i32, c: Rgb) -> Obj {
    let lb = LOGBRUSH {
        lbStyle: BS_SOLID,
        lbColor: COLORREF(c.colorref()),
        lbHatch: 0,
    };
    let style = PS_GEOMETRIC | PS_SOLID | PS_ENDCAP_ROUND | PS_JOIN_ROUND;
    Obj(unsafe { ExtCreatePen(style, width.max(1) as u32, &lb, None) }.into())
}

/// Whether Windows is set to dark mode for apps (default: light).
pub fn dark_mode() -> bool {
    let mut v = 1u32;
    let mut size = size_of::<u32>() as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut v as *mut u32).cast()),
            Some(&mut size),
        )
    };
    r == ERROR_SUCCESS && v == 0
}

fn monitor_at(pt: Option<POINT>) -> windows::Win32::Graphics::Gdi::HMONITOR {
    unsafe {
        match pt {
            Some(p) => MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST),
            None => MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY),
        }
    }
}

/// The DPI of the monitor at `pt` (None: the primary monitor).
pub fn dpi_at(pt: Option<POINT>) -> u32 {
    let (mut x, mut y) = (0u32, 0u32);
    unsafe {
        if GetDpiForMonitor(monitor_at(pt), MDT_EFFECTIVE_DPI, &mut x, &mut y).is_ok() && x > 0 {
            x
        } else {
            GetDpiForSystem().max(96)
        }
    }
}

/// The work area (without the taskbar) of the monitor at `pt` (None: the
/// primary monitor), in screen pixels.
pub fn work_area_at(pt: Option<POINT>) -> RECT {
    let mut mi = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        let _ = GetMonitorInfoW(monitor_at(pt), &mut mi);
    }
    mi.rcWork
}

/// A rounded rectangle, filled and/or with a 1px border (at least one).
/// `radius` is the corner radius in pixels; half the height makes a pill.
pub fn round_rect(hdc: HDC, r: RECT, radius: i32, fill: Option<Rgb>, border: Option<Rgb>) {
    let Some(edge) = border.or(fill) else { return };
    let p = pen(1, edge);
    let b = fill.map(brush);
    let _sp = select(hdc, p.0);
    let _sb = select(
        hdc,
        match &b {
            Some(b) => b.0,
            None => unsafe { GetStockObject(NULL_BRUSH) },
        },
    );
    unsafe {
        let _ = RoundRect(
            hdc,
            r.left,
            r.top,
            r.right,
            r.bottom,
            radius * 2,
            radius * 2,
        );
    }
}

/// A filled circle centred on (x, y).
pub fn dot(hdc: HDC, x: i32, y: i32, radius: i32, fill: Rgb) {
    let r = RECT {
        left: x - radius,
        top: y - radius,
        right: x + radius,
        bottom: y + radius,
    };
    round_rect(hdc, r, radius, Some(fill), None);
}

/// Draw `s` in `r` with the DC's current font. DT_NOPREFIX is always added,
/// so an '&' shows as itself.
pub fn text(hdc: HDC, r: RECT, s: &str, c: Rgb, flags: DRAW_TEXT_FORMAT) {
    let mut w: Vec<u16> = s.encode_utf16().collect();
    if w.is_empty() {
        return;
    }
    let mut r = r;
    unsafe {
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, COLORREF(c.colorref()));
        DrawTextW(hdc, &mut w, &mut r, flags | DT_NOPREFIX);
    }
}

/// The size `s` takes with the DC's current font, wrapped at `width` when
/// `flags` has DT_WORDBREAK.
pub fn measure(hdc: HDC, s: &str, width: i32, flags: DRAW_TEXT_FORMAT) -> (i32, i32) {
    let mut w: Vec<u16> = s.encode_utf16().collect();
    if w.is_empty() {
        return (0, line_height(hdc));
    }
    let mut r = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: 0,
    };
    unsafe {
        DrawTextW(hdc, &mut w, &mut r, flags | DT_CALCRECT | DT_NOPREFIX);
    }
    (r.right - r.left, r.bottom - r.top)
}

/// The line height of the DC's current font.
pub fn line_height(hdc: HDC) -> i32 {
    let mut tm = TEXTMETRICW::default();
    unsafe {
        let _ = GetTextMetricsW(hdc, &mut tm);
    }
    tm.tmHeight
}
