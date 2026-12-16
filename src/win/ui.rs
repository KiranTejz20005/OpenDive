//! The visible parts: a tray icon with a menu, a click-through overlay that
//! shows where OpenDive acts and what it is doing (excluded from its own
//! screenshots), a small "Ask OpenDive" box, and Yes/No confirmations. Plain
//! Win32 and GDI, set in the bundled Geist, light or dark like Windows.

use std::cell::RefCell;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, DRAW_TEXT_FORMAT, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_SINGLELINE, DT_VCENTER,
    DT_WORDBREAK, Ellipse, EndPaint, FillRect, GetDC, GetStockObject, HBRUSH, HDC, HGDIOBJ,
    InvalidateRect, LineTo, MoveToEx, NULL_BRUSH, PAINTSTRUCT, Polygon, ReleaseDC, RoundRect,
    ScreenToClient, SetBkColor, SetTextColor,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, EM_SETLIMITTEXT, EM_SETPASSWORDCHAR, ODS_FOCUS, ODS_SELECTED,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus, VK_ESCAPE, VK_RETURN};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::PCWSTR;

use super::paint::{self, Obj, Weight};
use super::{from_wide, wide};
use crate::config::Mode;
use crate::theme::{self, Activity, COLOR_KEY, Palette, geist_covers, scale};

/// A drawing on the overlay, in screen pixels.
#[derive(Debug, Clone, PartialEq)]
pub enum Shape {
    Dot {
        x: i32,
        y: i32,
        label: String,
    },
    Circle {
        x: i32,
        y: i32,
        r: i32,
    },
    Rect {
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        label: String,
    },
    Arrow {
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
    },
}

#[derive(Default)]
struct OverlayState {
    shapes: Vec<Shape>,
    status: String,
    listening: bool,
    working: bool,
}

impl OverlayState {
    fn activity(&self) -> Activity {
        Activity::of(self.listening, self.working)
    }
}

/// What the tray menu asks the app to do.
#[derive(Debug, Clone, PartialEq)]
pub enum TrayCmd {
    Ask,
    Mode(Mode),
    ToggleLive,
    ToggleSpeak,
    TogglePrivate,
    SetKey,
    OpenSettings,
    OpenLogs,
    Stop,
    Quit,
}

/// Ticks shown in the tray menu.
#[derive(Debug, Clone, Copy)]
pub struct MenuState {
    pub mode: Mode,
    pub live: bool,
    pub speak: bool,
    pub private: bool,
}

static OVERLAY: Mutex<Option<OverlayState>> = Mutex::new(None);
static OVERLAY_HWND: AtomicIsize = AtomicIsize::new(0);
static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
static MENU: Mutex<MenuState> = Mutex::new(MenuState {
    mode: Mode::DryRun,
    live: false,
    speak: true,
    private: false,
});
static EVENTS: OnceLock<Mutex<Sender<TrayCmd>>> = OnceLock::new();

const WM_REDRAW: u32 = WM_APP + 1;
const WM_TRAY: u32 = WM_APP + 2;
/// Fades an idle status line after `theme::status_hold_ms`.
const HIDE_TIMER: usize = 1;

fn with_overlay(f: impl FnOnce(&mut OverlayState)) {
    if let Ok(mut g) = OVERLAY.lock() {
        f(g.get_or_insert_with(OverlayState::default));
    }
    let h = OVERLAY_HWND.load(Ordering::SeqCst);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(h as *mut _)), WM_REDRAW, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn overlay_add(s: Shape) {
    with_overlay(|o| {
        o.shapes.push(s);
        if o.shapes.len() > 24 {
            o.shapes.remove(0);
        }
    });
}

pub fn overlay_clear() {
    with_overlay(|o| o.shapes.clear());
}

/// The status pill at the top of the screen; empty hides it. While idle it
/// fades after a few seconds.
pub fn overlay_status(text: &str) {
    let t = theme::clip(text, 140);
    with_overlay(|o| o.status = t);
}

/// The red "listening" dot. Turning it on clears the old status line, which
/// no longer describes what is happening.
pub fn overlay_listening(on: bool) {
    with_overlay(|o| {
        if on && !o.listening {
            o.status.clear();
        }
        o.listening = on;
    });
}

/// The blue "working" dot, while a request runs.
pub fn overlay_working(on: bool) {
    with_overlay(|o| o.working = on);
}

pub fn set_menu_state(s: MenuState) {
    if let Ok(mut g) = MENU.lock() {
        *g = s;
    }
}

fn send(cmd: TrayCmd) {
    if let Some(tx) = EVENTS.get()
        && let Ok(tx) = tx.lock()
    {
        let _ = tx.send(cmd);
    }
}

/// Ask before a risky step. Defaults to No.
pub fn confirm(what: &str, reason: &str) -> bool {
    let text = wide(&format!(
        "OpenDive wants to:\n\n{what}\n\nWhy it asks: {reason}\n\nRun it?"
    ));
    let title = wide("OpenDive: confirm");
    let r = unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2 | MB_TOPMOST | MB_SETFOREGROUND,
        )
    };
    r == IDYES
}

pub fn info(title: &str, text: &str) {
    let t = wide(text);
    let ti = wide(title);
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(t.as_ptr()),
            PCWSTR(ti.as_ptr()),
            MB_OK | MB_ICONINFORMATION | MB_TOPMOST | MB_SETFOREGROUND,
        );
    }
}

pub fn yes_no(title: &str, text: &str) -> bool {
    let t = wide(text);
    let ti = wide(title);
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(t.as_ptr()),
            PCWSTR(ti.as_ptr()),
            MB_YESNO | MB_ICONQUESTION | MB_TOPMOST | MB_SETFOREGROUND,
        ) == IDYES
    }
}

fn register(class: &str, proc_: WNDPROC, style: WNDCLASS_STYLES) -> Vec<u16> {
    let name = wide(class);
    unsafe {
        let inst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW {
            style,
            lpfnWndProc: proc_,
            hInstance: inst.into(),
            lpszClassName: PCWSTR(name.as_ptr()),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
    }
    name
}

// ---------- overlay ----------

fn virtual_screen() -> RECT {
    unsafe {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        RECT {
            left: x,
            top: y,
            right: x + GetSystemMetrics(SM_CXVIRTUALSCREEN),
            bottom: y + GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    }
}

const ONE_LINE: DRAW_TEXT_FORMAT =
    DRAW_TEXT_FORMAT(DT_SINGLELINE.0 | DT_VCENTER.0 | DT_END_ELLIPSIS.0 | DT_LEFT.0);

/// A small pill with a label, in the inverse colours so it reads on any
/// screen. `place` gets the chip's (width, height) and returns its top-left
/// in overlay pixels; the chip is then kept inside `bounds` (overlay size).
fn chip(
    hdc: HDC,
    label: &str,
    pal: &Palette,
    dpi: u32,
    bounds: (i32, i32),
    place: impl Fn(i32, i32) -> (i32, i32),
) {
    let px = |v| scale(v, dpi);
    let f = paint::font(px(12), Weight::Medium, geist_covers(label));
    let _f = paint::select(hdc, f.0);
    let (tw, _) = paint::measure(hdc, label, 0, DT_SINGLELINE);
    let pad = px(9);
    let w = tw.min(px(320)) + 2 * pad;
    let h = px(22).max(paint::line_height(hdc) + px(6));
    let (l, t) = place(w, h);
    let l = l.clamp(px(4), (bounds.0 - w - px(4)).max(px(4)));
    let t = t.clamp(0, (bounds.1 - h).max(0));
    let r = RECT {
        left: l,
        top: t,
        right: l + w,
        bottom: t + h,
    };
    paint::round_rect(hdc, r, h / 2, Some(pal.foreground), None);
    let inner = RECT {
        left: l + pad,
        right: l + w - pad,
        ..r
    };
    paint::text(hdc, inner, label, pal.background, ONE_LINE);
}

/// One shape: a halo stroke, then the accent stroke on top, so it shows on
/// light and dark screens alike; then its label.
fn draw_shape(hdc: HDC, s: &Shape, origin: (i32, i32), bounds: (i32, i32), pal: &Palette) {
    let (ox, oy) = origin;
    let at = match s {
        Shape::Dot { x, y, .. } | Shape::Circle { x, y, .. } | Shape::Rect { x, y, .. } => {
            POINT { x: *x, y: *y }
        }
        Shape::Arrow { x2, y2, .. } => POINT { x: *x2, y: *y2 },
    };
    let dpi = paint::dpi_at(Some(at));
    let px = |v| scale(v, dpi);
    let stroke = px(3).max(2);
    let ring = px(13);
    let pad = px(4);
    for (width, color) in [(stroke + 2 * px(2).max(1), pal.halo), (stroke, pal.accent)] {
        let pen = paint::pen(width, color);
        let fill = paint::brush(color);
        let _p = paint::select(hdc, pen.0);
        let _b = paint::select(hdc, unsafe { GetStockObject(NULL_BRUSH) });
        unsafe {
            match s {
                Shape::Dot { x, y, .. } => {
                    let (x, y) = (x - ox, y - oy);
                    let _ = Ellipse(hdc, x - ring, y - ring, x + ring + 1, y + ring + 1);
                    let _f = paint::select(hdc, fill.0);
                    let r = px(3);
                    let _ = Ellipse(hdc, x - r, y - r, x + r + 1, y + r + 1);
                }
                Shape::Circle { x, y, r } => {
                    let (x, y) = (x - ox, y - oy);
                    let _ = Ellipse(hdc, x - r, y - r, x + r + 1, y + r + 1);
                }
                Shape::Rect { x, y, w, h, .. } => {
                    let (x, y) = (x - ox, y - oy);
                    let c = px(8) * 2;
                    let _ = RoundRect(hdc, x - pad, y - pad, x + w + pad, y + h + pad, c, c);
                }
                Shape::Arrow { x1, y1, x2, y2 } => {
                    let (a, b, c, d) = (x1 - ox, y1 - oy, x2 - ox, y2 - oy);
                    let ang = ((d - b) as f64).atan2((c - a) as f64);
                    let len = (((c - a) as f64).powi(2) + ((d - b) as f64).powi(2)).sqrt();
                    let head = px(16) as f64;
                    // Stop the shaft inside the head so its round cap
                    // doesn't poke out past the tip.
                    let back = (head * 0.6).min(len);
                    let (ex, ey) = (
                        c - (back * ang.cos()).round() as i32,
                        d - (back * ang.sin()).round() as i32,
                    );
                    let _ = MoveToEx(hdc, a, b, None);
                    let _ = LineTo(hdc, ex, ey);
                    let wing = |da: f64| POINT {
                        x: c - (head * (ang + da).cos()).round() as i32,
                        y: d - (head * (ang + da).sin()).round() as i32,
                    };
                    let pts = [POINT { x: c, y: d }, wing(0.45), wing(-0.45)];
                    let _f = paint::select(hdc, fill.0);
                    let _ = Polygon(hdc, &pts);
                }
            }
        }
    }
    match s {
        Shape::Dot { x, y, label } if !label.is_empty() => {
            let (x, y) = (x - ox, y - oy);
            let gap = ring + px(8);
            chip(hdc, label, pal, dpi, bounds, |w, h| {
                // Right of the dot, or left of it at the screen's right edge.
                let l = if x + gap + w <= bounds.0 - px(4) {
                    x + gap
                } else {
                    x - gap - w
                };
                (l, y - h / 2)
            });
        }
        Shape::Rect {
            x, y, h: rh, label, ..
        } if !label.is_empty() => {
            let (x, y) = (x - ox, y - oy);
            let gap = pad + px(6);
            chip(hdc, label, pal, dpi, bounds, |_, h| {
                // Above the box, or below it at the top of the screen.
                let t = if y - gap - h >= 0 {
                    y - gap - h
                } else {
                    y + rh + gap
                };
                (x - pad, t)
            });
        }
        _ => {}
    }
}

/// The status pill: top centre of the primary monitor's work area, a state
/// dot (red listening, blue working, grey idle) and one line of Geist.
fn draw_status(hdc: HDC, line: &str, activity: Activity, origin: (i32, i32), pal: &Palette) {
    let dpi = paint::dpi_at(None);
    let work = paint::work_area_at(None);
    let px = |v| scale(v, dpi);
    let f = paint::font(px(14), Weight::Medium, geist_covers(line));
    let _f = paint::select(hdc, f.0);
    let (tw, _) = paint::measure(hdc, line, 0, DT_SINGLELINE);
    let work_w = work.right - work.left;
    let tw = tw.min((work_w - px(96)).min(px(900)).max(px(120)));
    let (pad_l, pad_r, dot, gap) = (px(16), px(18), px(8), px(10));
    let h = px(40).max(paint::line_height(hdc) + px(16));
    let w = pad_l + dot + gap + tw + pad_r;
    let left = work.left + (work_w - w) / 2 - origin.0;
    let top = work.top + px(14) - origin.1;
    let pill = RECT {
        left,
        top,
        right: left + w,
        bottom: top + h,
    };
    paint::round_rect(hdc, pill, h / 2, Some(pal.card), Some(pal.input));
    let (cx, cy) = (left + pad_l + dot / 2, top + h / 2);
    let color = match activity {
        Activity::Listening => {
            paint::dot(hdc, cx, cy, dot / 2 + px(3), pal.recording_soft);
            pal.recording
        }
        Activity::Working => pal.accent,
        Activity::Idle => pal.muted_foreground,
    };
    paint::dot(hdc, cx, cy, dot / 2, color);
    let text_rc = RECT {
        left: left + pad_l + dot + gap,
        right: pill.right - pad_r,
        ..pill
    };
    paint::text(hdc, text_rc, line, pal.foreground, ONE_LINE);
}

fn paint(hwnd: HWND) {
    let vs = virtual_screen();
    let origin = (vs.left, vs.top);
    let bounds = (vs.right - vs.left, vs.bottom - vs.top);
    let (shapes, status, activity) = match OVERLAY.lock() {
        Ok(g) => match g.as_ref() {
            Some(o) => (o.shapes.clone(), o.status.clone(), o.activity()),
            None => (Vec::new(), String::new(), Activity::Idle),
        },
        Err(_) => return,
    };
    let pal = theme::palette(paint::dark_mode());
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        {
            // Everything in the key colour is see-through. Nothing is
            // blended with it (GDI fills and strokes are not antialiased,
            // and text is only drawn on opaque chips), so no fringes.
            let key = paint::brush(COLOR_KEY);
            FillRect(hdc, &ps.rcPaint, HBRUSH(key.0.0));
        }
        for s in &shapes {
            draw_shape(hdc, s, origin, bounds, pal);
        }
        if let Some(line) = theme::status_line(&status, activity) {
            draw_status(hdc, &line, activity, origin, pal);
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

/// Start (or restart) the fade of an idle status line; cancel it otherwise.
fn schedule_hide(hwnd: HWND) {
    let hold = OVERLAY.lock().ok().and_then(|g| {
        g.as_ref()
            .filter(|o| o.activity() == Activity::Idle && !o.status.is_empty())
            .map(|o| theme::status_hold_ms(&o.status))
    });
    unsafe {
        match hold {
            Some(ms) => {
                SetTimer(Some(hwnd), HIDE_TIMER, ms, None);
            }
            None => {
                let _ = KillTimer(Some(hwnd), HIDE_TIMER);
            }
        }
    }
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_REDRAW => {
            unsafe {
                let vs = virtual_screen();
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    vs.left,
                    vs.top,
                    vs.right - vs.left,
                    vs.bottom - vs.top,
                    SWP_NOACTIVATE,
                );
                let _ = InvalidateRect(Some(hwnd), None, true);
            }
            schedule_hide(hwnd);
            LRESULT(0)
        }
        WM_TIMER if wp.0 == HIDE_TIMER => {
            unsafe {
                let _ = KillTimer(Some(hwnd), HIDE_TIMER);
            }
            let mut hid = false;
            if let Ok(mut g) = OVERLAY.lock()
                && let Some(o) = g.as_mut()
                && o.activity() == Activity::Idle
            {
                hid = !o.status.is_empty();
                o.status.clear();
            }
            if hid {
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, true);
                }
            }
            LRESULT(0)
        }
        // Light/dark switch, screens added or moved, a new scale: repaint.
        WM_SETTINGCHANGE | WM_DISPLAYCHANGE | WM_DPICHANGED => {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_REDRAW, WPARAM(0), LPARAM(0));
            }
            if msg == WM_DPICHANGED {
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
            }
        }
        WM_ERASEBKGND => LRESULT(1),
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn create_overlay() {
    let class = register("OpenDiveOverlay", Some(overlay_proc), WNDCLASS_STYLES(0));
    let vs = virtual_screen();
    unsafe {
        let inst = GetModuleHandleW(None).unwrap_or_default();
        let Ok(h) = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            PCWSTR(class.as_ptr()),
            PCWSTR::null(),
            WS_POPUP,
            vs.left,
            vs.top,
            vs.right - vs.left,
            vs.bottom - vs.top,
            None,
            None,
            Some(inst.into()),
            None,
        ) else {
            return;
        };
        let _ = SetLayeredWindowAttributes(h, COLORREF(COLOR_KEY.colorref()), 255, LWA_COLORKEY);
        // Keep our drawings out of our own screenshots (Windows 10 2004+).
        let _ = SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE);
        let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
        OVERLAY_HWND.store(h.0 as isize, Ordering::SeqCst);
    }
}

// ---------- tray ----------

/// Append a line to the app log (for problems with no window to show them in).
fn log_line(line: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(crate::config::data_dir().join("opendive.log"))
    {
        let _ = writeln!(f, "{line}");
    }
}

/// The OpenDive icon from the exe's resources (id 1), at the tray's size.
fn app_icon() -> HICON {
    unsafe {
        let module = GetModuleHandleW(None).unwrap_or_default();
        let (cx, cy) = (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON));
        match LoadImageW(
            Some(module.into()),
            PCWSTR(std::ptr::without_provenance(1)), /* MAKEINTRESOURCE(1) */
            IMAGE_ICON,
            cx,
            cy,
            LR_DEFAULTCOLOR,
        ) {
            Ok(h) if !h.is_invalid() => HICON(h.0),
            _ => LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
        }
    }
}

/// The OpenDive icon for a window's title in the taskbar and Alt+Tab.
/// Shared: the system owns it, so it is never destroyed.
fn window_icon(big: bool) -> Option<HICON> {
    let (cx, cy) = if big {
        (SM_CXICON, SM_CYICON)
    } else {
        (SM_CXSMICON, SM_CYSMICON)
    };
    unsafe {
        let module = GetModuleHandleW(None).ok()?;
        let h = LoadImageW(
            Some(module.into()),
            PCWSTR(std::ptr::without_provenance(1)), /* MAKEINTRESOURCE(1) */
            IMAGE_ICON,
            GetSystemMetrics(cx),
            GetSystemMetrics(cy),
            LR_DEFAULTCOLOR | LR_SHARED,
        )
        .ok()?;
        (!h.is_invalid()).then_some(HICON(h.0))
    }
}

fn icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    };
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = app_icon();
    let tip = "OpenDive\nHold Ctrl+Space to talk · Esc twice to stop";
    for (i, c) in tip.encode_utf16().take(127).enumerate() {
        nid.szTip[i] = c;
    }
    nid
}

fn append(menu: HMENU, id: usize, label: &str, checked: bool) {
    let w = wide(label);
    let flags = if checked {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING
    };
    unsafe {
        let _ = AppendMenuW(menu, flags, id, PCWSTR(w.as_ptr()));
    }
}

fn separator(menu: HMENU) {
    unsafe {
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    }
}

const ID_ASK: usize = 1;
/// Menu ids ID_MODE.. in this order, shown as one radio group.
const ID_MODE: usize = 10;
const MODES: [(Mode, &str); 4] = [
    (Mode::DryRun, "Dry run \u{2014} show, don't act"),
    (Mode::Guide, "Guide \u{2014} point, I click"),
    (Mode::Drive, "Drive \u{2014} act for me"),
    (Mode::Background, "Background \u{2014} keys only"),
];

fn show_menu(hwnd: HWND) {
    let st = MENU.lock().map(|g| *g).unwrap_or(MenuState {
        mode: Mode::DryRun,
        live: false,
        speak: true,
        private: false,
    });
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        append(menu, ID_ASK, "Ask OpenDive…", false);
        separator(menu);
        for (i, (_, label)) in MODES.iter().enumerate() {
            append(menu, ID_MODE + i, label, false);
        }
        let current = MODES.iter().position(|(m, _)| *m == st.mode).unwrap_or(0);
        let _ = CheckMenuRadioItem(
            menu,
            ID_MODE as u32,
            (ID_MODE + MODES.len() - 1) as u32,
            (ID_MODE + current) as u32,
            MF_BYCOMMAND.0,
        );
        separator(menu);
        append(menu, 20, "Live mode \u{2014} always listening", st.live);
        append(menu, 21, "Speak replies", st.speak);
        append(
            menu,
            22,
            "Private mode \u{2014} front window only",
            st.private,
        );
        separator(menu);
        append(menu, 30, "API keys…", false);
        append(menu, 31, "Open settings file", false);
        append(menu, 32, "Open run logs", false);
        separator(menu);
        append(menu, 40, "Stop\tEsc twice", false);
        append(menu, 41, "Quit OpenDive", false);
        // Bold: what a left click on the icon does.
        let _ = SetMenuDefaultItem(menu, ID_ASK as u32, 0);
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        let _ = SetForegroundWindow(hwnd);
        let id = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            p.x,
            p.y,
            None,
            hwnd,
            None,
        )
        .0 as usize;
        // So the menu closes properly when clicked away (KB135788).
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        let cmd = match id {
            ID_ASK => Some(TrayCmd::Ask),
            i if (ID_MODE..ID_MODE + MODES.len()).contains(&i) => {
                Some(TrayCmd::Mode(MODES[i - ID_MODE].0))
            }
            20 => Some(TrayCmd::ToggleLive),
            21 => Some(TrayCmd::ToggleSpeak),
            22 => Some(TrayCmd::TogglePrivate),
            30 => Some(TrayCmd::SetKey),
            31 => Some(TrayCmd::OpenSettings),
            32 => Some(TrayCmd::OpenLogs),
            40 => Some(TrayCmd::Stop),
            41 => Some(TrayCmd::Quit),
            _ => None,
        };
        if let Some(c) = cmd {
            send(c);
        }
    }
}

unsafe extern "system" fn tray_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            match (lp.0 as u32) & 0xFFFF {
                WM_LBUTTONUP => send(TrayCmd::Ask),
                WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            unsafe {
                let nid = icon_data(hwnd);
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                let o = OVERLAY_HWND.swap(0, Ordering::SeqCst);
                if o != 0 {
                    let _ = DestroyWindow(HWND(o as *mut _));
                }
                let _ = DestroyWindow(hwnd);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// Create the overlay and tray on this thread and run its message loop until
/// `quit_ui`. Tray choices arrive on `events`.
pub fn run_ui(events: Sender<TrayCmd>) {
    let _ = EVENTS.set(Mutex::new(events));
    paint::load_fonts();
    create_overlay();
    let class = register("OpenDiveTray", Some(tray_proc), WNDCLASS_STYLES(0));
    unsafe {
        let inst = GetModuleHandleW(None).unwrap_or_default();
        let title = wide("OpenDive");
        let h = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(inst.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                log_line(&format!("tray window failed: {e}"));
                return;
            }
        };
        TRAY_HWND.store(h.0 as isize, Ordering::SeqCst);
        let nid = icon_data(h);
        if !Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
            log_line("tray icon was refused by the shell");
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

pub fn quit_ui() {
    let h = TRAY_HWND.load(Ordering::SeqCst);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(h as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

// ---------- input box ----------

const ID_EDIT: i32 = 100;
const HINT: &str = "Enter to submit \u{b7} Esc to cancel";

/// What the input box paints, kept for its window's lifetime. One per
/// thread: each box runs its own message loop on the thread that asked.
struct InputUi {
    title: String,
    prompt: String,
    pal: &'static Palette,
    dpi: u32,
    title_font: Obj,
    prompt_font: Obj,
    edit_font: Obj,
    button_font: Obj,
    hint_font: Obj,
    field_brush: Obj,
    title_rc: RECT,
    prompt_rc: RECT,
    field_rc: RECT,
    hint_rc: RECT,
    edit: HWND,
}

thread_local! {
    static INPUT: RefCell<Option<InputUi>> = const { RefCell::new(None) };
}

/// Run `f` on this thread's input box state, if it is there and free.
fn with_input<R>(f: impl FnOnce(&InputUi) -> R) -> Option<R> {
    INPUT.with(|c| c.try_borrow().ok().and_then(|g| g.as_ref().map(f)))
}

fn finish(hwnd: HWND, ok: bool) {
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, if ok { 1 } else { 2 });
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

fn paint_input(hwnd: HWND, ui: &InputUi) {
    let pal = ui.pal;
    let px = |v| scale(v, ui.dpi);
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        {
            let bg = paint::brush(pal.card);
            FillRect(hdc, &rc, HBRUSH(bg.0.0));
        }
        // Hairline edge (Windows 11 also rounds the corners and draws its
        // own border in the same colour).
        paint::round_rect(hdc, rc, 0, None, Some(pal.border));
        {
            let _f = paint::select(hdc, ui.title_font.0);
            paint::text(hdc, ui.title_rc, &ui.title, pal.foreground, ONE_LINE);
        }
        {
            let _f = paint::select(hdc, ui.prompt_font.0);
            paint::text(
                hdc,
                ui.prompt_rc,
                &ui.prompt,
                pal.muted_foreground,
                DT_WORDBREAK | DT_LEFT | DT_END_ELLIPSIS,
            );
        }
        let focused = GetFocus() == ui.edit;
        let edge = if focused {
            pal.muted_foreground
        } else {
            pal.input
        };
        paint::round_rect(hdc, ui.field_rc, px(8), Some(pal.background), Some(edge));
        {
            let _f = paint::select(hdc, ui.hint_font.0);
            paint::text(hdc, ui.hint_rc, HINT, pal.muted_foreground, ONE_LINE);
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

/// OK is the filled primary button, Cancel the outlined one.
fn draw_button(dis: &DRAWITEMSTRUCT, ui: &InputUi) {
    let pal = ui.pal;
    let hdc = dis.hDC;
    let r = dis.rcItem;
    let pressed = dis.itemState.0 & ODS_SELECTED.0 != 0;
    let focus = dis.itemState.0 & ODS_FOCUS.0 != 0;
    let primary = dis.CtlID == IDOK.0 as u32;
    unsafe {
        let bg = paint::brush(pal.card);
        FillRect(hdc, &r, HBRUSH(bg.0.0));
    }
    let radius = scale(8, ui.dpi);
    let (fill, edge, ink, label) = if primary {
        let fill = if pressed {
            pal.muted_foreground
        } else {
            pal.foreground
        };
        (fill, None, pal.background, "OK")
    } else {
        let fill = if pressed { pal.muted } else { pal.card };
        let edge = if focus {
            pal.muted_foreground
        } else {
            pal.input
        };
        (fill, Some(edge), pal.foreground, "Cancel")
    };
    paint::round_rect(hdc, r, radius, Some(fill), edge);
    if primary && focus {
        // A keyboard focus ring inside the filled button.
        let i = scale(3, ui.dpi);
        let inner = RECT {
            left: r.left + i,
            top: r.top + i,
            right: r.right - i,
            bottom: r.bottom - i,
        };
        paint::round_rect(hdc, inner, radius - i, None, Some(pal.background));
    }
    let _f = paint::select(hdc, ui.button_font.0);
    paint::text(hdc, r, label, ink, DT_SINGLELINE | DT_VCENTER | DT_CENTER);
}

unsafe extern "system" fn input_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = (wp.0 & 0xFFFF) as i32;
            let code = ((wp.0 >> 16) & 0xFFFF) as u32;
            if id == IDOK.0 || id == IDCANCEL.0 {
                finish(hwnd, id == IDOK.0);
            } else if id == ID_EDIT && (code == EN_SETFOCUS || code == EN_KILLFOCUS) {
                // Repaint the field's border for the focus change.
                if let Some(r) = with_input(|ui| ui.field_rc) {
                    unsafe {
                        let _ = InvalidateRect(Some(hwnd), Some(&r), false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_PAINT => {
            if with_input(|ui| paint_input(hwnd, ui)).is_none() {
                return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_DRAWITEM => {
            let dis = unsafe { &*(lp.0 as *const DRAWITEMSTRUCT) };
            match with_input(|ui| draw_button(dis, ui)) {
                Some(()) => LRESULT(1),
                None => LRESULT(0),
            }
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wp.0 as *mut _);
            match with_input(|ui| unsafe {
                SetTextColor(hdc, COLORREF(ui.pal.foreground.colorref()));
                SetBkColor(hdc, COLORREF(ui.pal.background.colorref()));
                ui.field_brush.0.0 as isize
            }) {
                Some(b) => LRESULT(b),
                None => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
            }
        }
        // No title bar: drag the box by its background.
        // (A click in the field around the edit focuses the edit instead.)
        WM_NCHITTEST => {
            let hit = unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
            let mut p = POINT {
                x: (lp.0 & 0xFFFF) as i16 as i32,
                y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32,
            };
            unsafe {
                let _ = ScreenToClient(hwnd, &mut p);
            }
            let in_field = with_input(|ui| {
                let r = ui.field_rc;
                p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom
            })
            .unwrap_or(false);
            if hit.0 == HTCLIENT as isize && !in_field {
                LRESULT(HTCAPTION as isize)
            } else {
                hit
            }
        }
        WM_LBUTTONDOWN => {
            if let Some(edit) = with_input(|ui| ui.edit) {
                unsafe {
                    let _ = SetFocus(Some(edit));
                }
            }
            LRESULT(0)
        }
        WM_NCLBUTTONDBLCLK => LRESULT(0),
        WM_CLOSE => {
            finish(hwnd, false);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn child(
    parent: HWND,
    class: &str,
    text: &str,
    style: WINDOW_STYLE,
    rect: RECT,
    id: i32,
    font: HGDIOBJ,
) -> HWND {
    let c = wide(class);
    let t = wide(text);
    unsafe {
        let h = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(c.as_ptr()),
            PCWSTR(t.as_ptr()),
            WS_CHILD | WS_VISIBLE | style,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            Some(parent),
            Some(HMENU(id as isize as *mut _)),
            None,
            None,
        )
        .unwrap_or_default();
        SendMessageW(
            h,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
        h
    }
}

fn rect(left: i32, top: i32, width: i32, height: i32) -> RECT {
    RECT {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

/// A one-line text box. Returns None when cancelled. `secret` hides typing
/// (for API keys). Enter submits, Esc cancels. Runs its own message loop on
/// the calling thread.
pub fn input_box(title: &str, prompt: &str, secret: bool) -> Option<String> {
    let class = register("OpenDiveInput", Some(input_proc), CS_DROPSHADOW);
    let mut cursor = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut cursor);
    }
    // Sized for, and centred on, the monitor the pointer is on (where the
    // tray icon was clicked).
    let dpi = paint::dpi_at(Some(cursor));
    let work = paint::work_area_at(Some(cursor));
    let pal = theme::palette(paint::dark_mode());
    let px = |v| scale(v, dpi);
    let geist = geist_covers(title) && geist_covers(prompt);
    let title_font = paint::font(px(16), Weight::Medium, geist);
    let prompt_font = paint::font(px(13), Weight::Regular, geist);
    let edit_font = paint::font(px(14), Weight::Regular, true);
    let button_font = paint::font(px(13), Weight::Medium, true);
    let hint_font = paint::font(px(12), Weight::Regular, true);

    // Layout, measured with the real fonts.
    let width = px(460).min((work.right - work.left) - px(32));
    let pad = px(24);
    let inner = width - 2 * pad;
    let (title_h, prompt_h, edit_h, ok_w, cancel_w) = unsafe {
        let dc = GetDC(None);
        let line = |f: &Obj| {
            let _s = paint::select(dc, f.0);
            paint::line_height(dc)
        };
        let title_h = line(&title_font);
        let edit_h = line(&edit_font);
        let prompt_h = {
            let _s = paint::select(dc, prompt_font.0);
            let max = 4 * paint::line_height(dc);
            if prompt.is_empty() {
                0
            } else {
                paint::measure(dc, prompt, inner, DT_WORDBREAK).1.min(max)
            }
        };
        let (ok_w, cancel_w) = {
            let _s = paint::select(dc, button_font.0);
            let w = |s| (paint::measure(dc, s, 0, DT_SINGLELINE).0 + px(36)).max(px(80));
            (w("OK"), w("Cancel"))
        };
        ReleaseDC(None, dc);
        (title_h, prompt_h, edit_h, ok_w, cancel_w)
    };
    let mut y = pad - px(2);
    let title_rc = rect(pad, y, inner, title_h);
    y += title_h;
    let prompt_rc = rect(pad, y + px(4), inner, prompt_h);
    if prompt_h > 0 {
        y += px(4) + prompt_h;
    }
    y += px(16);
    let field_h = px(40).max(edit_h + px(16));
    let field_rc = rect(pad, y, inner, field_h);
    let edit_rc = rect(
        pad + px(12),
        y + (field_h - edit_h) / 2,
        inner - px(24),
        edit_h,
    );
    y += field_h + px(20);
    let button_h = px(34);
    let cancel_rc = rect(width - pad - cancel_w, y, cancel_w, button_h);
    let ok_rc = rect(cancel_rc.left - px(8) - ok_w, y, ok_w, button_h);
    let hint_rc = RECT {
        left: pad,
        top: y,
        right: ok_rc.left - px(12),
        bottom: y + button_h,
    };
    let height = y + button_h + pad;

    INPUT.with(|c| {
        *c.borrow_mut() = Some(InputUi {
            title: title.to_string(),
            prompt: prompt.to_string(),
            pal,
            dpi,
            title_font,
            prompt_font,
            edit_font,
            button_font,
            hint_font,
            field_brush: paint::brush(pal.background),
            title_rc,
            prompt_rc,
            field_rc,
            hint_rc,
            edit: HWND::default(),
        })
    });
    let t = wide(title);
    let result = unsafe {
        let x = work.left + ((work.right - work.left) - width) / 2;
        let y = work.top + ((work.bottom - work.top) - height) / 2;
        match CreateWindowExW(
            WS_EX_TOPMOST,
            PCWSTR(class.as_ptr()),
            PCWSTR(t.as_ptr()),
            WS_POPUP | WS_CLIPCHILDREN,
            x,
            y,
            width,
            height,
            None,
            None,
            None,
            None,
        ) {
            Ok(hwnd) => Some(run_input(hwnd, secret, edit_rc, ok_rc, cancel_rc, pal)),
            Err(_) => None,
        }
    };
    // After DestroyWindow: nothing uses the fonts and brush any more.
    INPUT.with(|c| c.borrow_mut().take());
    result.flatten()
}

fn run_input(
    hwnd: HWND,
    secret: bool,
    edit_rc: RECT,
    ok_rc: RECT,
    cancel_rc: RECT,
    pal: &Palette,
) -> Option<String> {
    // Raw handles: InputUi owns and later deletes these fonts.
    let fonts = INPUT.with(|c| {
        c.borrow()
            .as_ref()
            .map(|ui| (ui.edit_font.0, ui.button_font.0))
    });
    let Some((edit_font, button_font)) = fonts else {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return None;
    };
    let mut es = WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32);
    if secret {
        es |= WINDOW_STYLE(ES_PASSWORD as u32);
    }
    let edit = child(hwnd, "EDIT", "", es, edit_rc, ID_EDIT, edit_font);
    let owner = WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32);
    child(hwnd, "BUTTON", "OK", owner, ok_rc, IDOK.0, button_font);
    let cancel = child(
        hwnd,
        "BUTTON",
        "Cancel",
        owner,
        cancel_rc,
        IDCANCEL.0,
        button_font,
    );
    INPUT.with(|c| {
        if let Some(ui) = c.borrow_mut().as_mut() {
            ui.edit = edit;
        }
    });
    unsafe {
        SendMessageW(edit, EM_SETLIMITTEXT, Some(WPARAM(4000)), Some(LPARAM(0)));
        if secret {
            SendMessageW(
                edit,
                EM_SETPASSWORDCHAR,
                Some(WPARAM(0x2022)),
                Some(LPARAM(0)),
            );
        }
        // Windows 11: rounded corners and a hairline border in our colour.
        // Earlier Windows ignores both and shows the square edge we paint.
        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            std::ptr::from_ref(&corner).cast(),
            size_of_val(&corner) as u32,
        );
        let border = COLORREF(pal.border.colorref());
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            std::ptr::from_ref(&border).cast(),
            size_of::<COLORREF>() as u32,
        );
        for (kind, big) in [(ICON_BIG, true), (ICON_SMALL, false)] {
            if let Some(icon) = window_icon(big) {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(kind as usize)),
                    Some(LPARAM(icon.0 as isize)),
                );
            }
        }
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(edit));
        let mut msg = MSG::default();
        while GetWindowLongPtrW(hwnd, GWLP_USERDATA) == 0
            && GetMessageW(&mut msg, None, 0, 0).as_bool()
        {
            if msg.message == WM_KEYDOWN && (msg.hwnd == hwnd || IsChild(hwnd, msg.hwnd).as_bool())
            {
                let key = msg.wParam.0 as u16;
                if key == VK_RETURN.0 || key == VK_ESCAPE.0 {
                    finish(hwnd, key == VK_RETURN.0 && GetFocus() != cancel);
                    continue;
                }
            }
            if !IsDialogMessageW(hwnd, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let ok = GetWindowLongPtrW(hwnd, GWLP_USERDATA) == 1;
        let mut buf = vec![0u16; 4096];
        GetWindowTextW(edit, &mut buf);
        let _ = DestroyWindow(hwnd);
        let text = from_wide(&buf).trim().to_string();
        (ok && !text.is_empty()).then_some(text)
    }
}
