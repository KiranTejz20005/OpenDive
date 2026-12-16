//! The visible parts: a tray icon with a menu, a click-through overlay that
//! shows where OpenDive acts (excluded from its own screenshots), the notch
//! at the top of the screen (type, talk, pick a model), a small text box,
//! and Yes/No confirmations. Plain Win32 and GDI, set in the bundled Geist,
//! light or dark like Windows.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_CLOAKED, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    DwmGetWindowAttribute, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, DRAW_TEXT_FORMAT, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_SINGLELINE, DT_VCENTER,
    DT_WORDBREAK, Ellipse, EndPaint, FillRect, GetDC, GetStockObject, HBRUSH, HDC, HGDIOBJ,
    InvalidateRect, LineTo, MoveToEx, NULL_BRUSH, PAINTSTRUCT, Polygon, ReleaseDC, RoundRect,
    ScreenToClient, SetBkColor, SetTextColor,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, EM_SETLIMITTEXT, EM_SETPASSWORDCHAR, EM_SETSEL, ODS_FOCUS, ODS_SELECTED,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, SetFocus, VK_CONTROL, VK_ESCAPE, VK_RETURN,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::PCWSTR;

use super::hook::AGENT_ACTIVE;
use super::paint::{self, Obj, Weight};
use super::{from_wide, wide};
use crate::config::{Mode, PRESETS};
use crate::theme::{self, Activity, COLOR_KEY, NotchMode, Palette, geist_covers, scale};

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

/// What the tray menu and the notch ask the app to do.
#[derive(Debug, Clone, PartialEq)]
pub enum TrayCmd {
    /// Open the notch and focus it so the user can type.
    FocusNotch,
    /// Run this text on the agent.
    Submit(String),
    /// Start the microphone, or stop it and transcribe.
    ToggleTalk,
    /// Switch the planner to this provider spec.
    SetProvider(String),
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
static NOTCH_HWND: AtomicIsize = AtomicIsize::new(0);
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
const WM_NOTCH: u32 = WM_APP + 3;
const WM_NOTCH_FOCUS: u32 = WM_APP + 4;
/// The notch was activated without asking for it: give the keyboard back.
const WM_NOTCH_GIVE_BACK: u32 = WM_APP + 5;
/// Fades an idle status line after `theme::status_hold_ms`.
const HIDE_TIMER: usize = 1;
const NOTCH_HINT: &str = "Tell OpenDive what to do\u{2026}";
const NOTCH_MAX_CHARS: usize = 2000;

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
    post_notch(WM_NOTCH);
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

/// Status text for the notch; empty hides it once listening and working are
/// off. While idle it fades after a few seconds.
pub fn overlay_status(text: &str) {
    let t = theme::clip(text, 140);
    with_overlay(|o| o.status = t);
}

/// The notch's listening pill. Turning it on clears the old status line,
/// which no longer describes what is happening.
pub fn overlay_listening(on: bool) {
    with_overlay(|o| {
        if on && !o.listening {
            o.status.clear();
        }
        o.listening = on;
    });
}

/// The notch shows a working line while a request runs.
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

fn paint(hwnd: HWND) {
    let vs = virtual_screen();
    let origin = (vs.left, vs.top);
    let bounds = (vs.right - vs.left, vs.bottom - vs.top);
    let shapes = match OVERLAY.lock() {
        Ok(g) => g.as_ref().map(|o| o.shapes.clone()).unwrap_or_default(),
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
            // The overlay is full-screen and topmost; put the notch back
            // above it so its clicks are not covered.
            raise_notch();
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
                post_notch(WM_NOTCH);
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

// ---------- notch ----------
//
// A pill only as big as what it draws, keyed with COLOR_KEY like the
// overlay. It is topmost and a tool window, and left out of screenshots.
// It takes clicks (not WS_EX_TRANSPARENT), except while a run acts: then the
// agent's own clicks near the top of the screen reach the app under it. A
// click activates it only when it opens the command bar (WM_MOUSEACTIVATE),
// and closing the bar hands the keyboard back to the window that had it, so
// the agent never types into the notch. The bar's text is a borderless EDIT,
// so paste, selection and IME work as anywhere else in Windows.

struct NotchState {
    expanded: bool,
    provider: String,
    first_action: String,
    saw_listen: bool,
    saw_work: bool,
}

static NOTCH: Mutex<NotchState> = Mutex::new(NotchState {
    expanded: false,
    provider: String::new(),
    first_action: String::new(),
    saw_listen: false,
    saw_work: false,
});
/// The command bar's EDIT, a child of the notch.
static NOTCH_EDIT: AtomicIsize = AtomicIsize::new(0);
/// The EDIT's own window procedure, which `notch_edit_proc` wraps.
static NOTCH_EDIT_PROC: AtomicIsize = AtomicIsize::new(0);
/// The window that had the keyboard before the command bar took it.
static NOTCH_PREV_FG: AtomicIsize = AtomicIsize::new(0);
/// Set while the notch activates itself on purpose (a click that opens the
/// bar, a popup menu); any other activation is handed straight back.
static NOTCH_SELF_ACTIVATE: AtomicBool = AtomicBool::new(false);
/// Set while a popup menu of the notch is open: it needs the notch to stay
/// the foreground window, or it closes.
static NOTCH_IN_MENU: AtomicBool = AtomicBool::new(false);
/// The bar's fill behind the EDIT's text; lives as long as the process.
static NOTCH_FILL_BRUSH: AtomicIsize = AtomicIsize::new(0);

const ID_NOTCH_EDIT: i32 = 400;
const EM_SETMARGINS_MSG: u32 = 0x00D3;
const EC_LEFT_RIGHT: usize = 0x0001 | 0x0002;

/// A notch font's pixel size, whether it is medium, and whether it is Geist.
type FontKey = (i32, bool, bool);

thread_local! {
    /// Fonts the notch draws with, by (px, medium, geist). The notch only
    /// paints on the UI thread. Rc: a font evicted while it is selected
    /// lives until its last user drops it.
    static NOTCH_FONTS: RefCell<Vec<(FontKey, Rc<Obj>)>> =
        const { RefCell::new(Vec::new()) };
    /// The EDIT's current font.
    static NOTCH_EDIT_FONT: RefCell<Option<Rc<Obj>>> = const { RefCell::new(None) };
}

/// A notch font, made once per size instead of on every paint.
fn notch_font(px: i32, weight: Weight, geist: bool) -> Rc<Obj> {
    let key = (px, matches!(weight, Weight::Medium), geist);
    NOTCH_FONTS.with(|c| {
        let mut v = c.borrow_mut();
        if let Some((_, f)) = v.iter().find(|(k, _)| *k == key) {
            return f.clone();
        }
        if v.len() >= 12 {
            v.remove(0);
        }
        let f = Rc::new(paint::font(px, weight, geist));
        v.push((key, f.clone()));
        f
    })
}

struct Geom {
    mode: NotchMode,
    size: (i32, i32),
    pill: RECT,
    spark: RECT,
    text: RECT,
    wave: RECT,
    model: RECT,
    chevron: RECT,
    caption_rc: RECT,
    body: String,
    model_name: String,
    caption: String,
    /// A request is running or the agent is acting.
    busy: bool,
}

fn post_notch(msg: u32) {
    let h = NOTCH_HWND.load(Ordering::SeqCst);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(h as *mut _)), msg, WPARAM(0), LPARAM(0));
        }
    }
}

fn raise_notch() {
    let h = NOTCH_HWND.load(Ordering::SeqCst);
    if h == 0 {
        return;
    }
    unsafe {
        let _ = SetWindowPos(
            HWND(h as *mut _),
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOREDRAW,
        );
    }
}

fn notch_edit() -> Option<HWND> {
    let h = NOTCH_EDIT.load(Ordering::SeqCst);
    (h != 0).then_some(HWND(h as *mut _))
}

/// Open the command bar and focus it. Safe to call from any thread.
pub fn focus_notch() {
    post_notch(WM_NOTCH_FOCUS);
}

/// The model name drawn in the command bar.
pub fn set_notch_provider(spec: &str) {
    if let Ok(mut n) = NOTCH.lock() {
        n.provider = spec.to_string();
    }
    post_notch(WM_NOTCH);
}

/// The "first action …" caption. `None` clears it.
pub fn set_notch_first_action(label: Option<&str>) {
    if let Ok(mut n) = NOTCH.lock() {
        n.first_action = label.unwrap_or("").to_string();
    }
    post_notch(WM_NOTCH);
}

fn overlay_flags() -> (String, bool, bool) {
    match OVERLAY.lock() {
        Ok(g) => match g.as_ref() {
            Some(o) => (o.status.clone(), o.listening, o.working),
            None => (String::new(), false, false),
        },
        Err(_) => (String::new(), false, false),
    }
}

fn note_activity(n: &mut NotchState, listening: bool, working: bool) {
    // A run or a recording takes the pill back from the command bar. Opening
    // the bar during a run sets the flags first, so that click is kept.
    if listening && !n.saw_listen {
        n.expanded = false;
    }
    if working && !n.saw_work {
        n.expanded = false;
    }
    n.saw_listen = listening;
    n.saw_work = working;
}

fn flat_line(s: &str) -> String {
    s.trim().replace(['\r', '\n'], " ")
}

fn notch_origin(w: i32) -> (i32, i32) {
    let work = paint::work_area_at(None);
    let y = work.top + scale(6, paint::dpi_at(None));
    let x = work.left + (work.right - work.left - w) / 2;
    (x, y)
}

fn geom(hwnd: HWND) -> Geom {
    let (status, listening, working) = overlay_flags();
    let busy = working || AGENT_ACTIVE.load(Ordering::SeqCst);
    let Some((expanded, provider, first_action)) = NOTCH.lock().ok().map(|mut n| {
        note_activity(&mut n, listening, working);
        (n.expanded, n.provider.clone(), n.first_action.clone())
    }) else {
        return rest_geom();
    };
    let mode = theme::notch_mode(expanded, listening, working, !status.is_empty());
    let dpi = paint::dpi_at(None);
    let px = |v| scale(v, dpi);
    let model_name = theme::model_label(&provider);
    let caption = if matches!(mode, NotchMode::Bar | NotchMode::Work) {
        first_action
    } else {
        String::new()
    };
    let body = match mode {
        NotchMode::Listen => "Listening".to_string(),
        NotchMode::Work => {
            let raw = theme::status_line(&status, Activity::of(false, working))
                .unwrap_or_else(|| "Working…".into());
            let line = flat_line(&raw);
            if line.is_empty() {
                "Working…".into()
            } else {
                line
            }
        }
        // The bar's text is the EDIT's; nothing to draw for Rest.
        NotchMode::Bar | NotchMode::Rest => String::new(),
    };
    let (model_w, work_w, cap_w) =
        measure_notch(hwnd, px(12), px(13), px(10), &model_name, &body, &caption);
    let (w, h) = match mode {
        NotchMode::Rest => (px(theme::NOTCH_REST_W), px(theme::NOTCH_REST_H)),
        NotchMode::Listen => (px(theme::NOTCH_LISTEN_W), px(theme::NOTCH_LISTEN_H)),
        NotchMode::Bar => (px(theme::NOTCH_BAR_W), px(theme::NOTCH_BAR_H)),
        NotchMode::Work => {
            let pad = px(12);
            let inner = pad + px(18) + px(8) + work_w + pad;
            let mut width = inner.clamp(px(theme::NOTCH_LISTEN_W), px(theme::NOTCH_WORK_MAX_W));
            if !caption.is_empty() {
                width = width.max(cap_w).min(px(theme::NOTCH_BAR_W));
            }
            (width, px(theme::NOTCH_WORK_H))
        }
    };
    let mut size_h = h;
    let caption_rc = if caption.is_empty() {
        RECT::default()
    } else {
        let gap = px(3);
        let ch = px(14);
        size_h += gap + ch;
        RECT {
            left: 0,
            top: h + gap,
            right: w,
            bottom: h + gap + ch,
        }
    };
    let spark_w = px(18);
    let spark = if mode == NotchMode::Rest {
        rect((w - spark_w) / 2, (h - spark_w) / 2, spark_w, spark_w)
    } else {
        rect(px(12), (h - spark_w) / 2, spark_w, spark_w)
    };
    let (text_rc, wave, model, chevron) = if mode == NotchMode::Bar {
        let pad_r = px(12);
        let gap = px(8);
        let chev_w = px(8);
        let right = w - pad_r;
        let chevron = rect(right - chev_w, (h - px(5)) / 2, chev_w, px(5));
        let mw = model_w.min(px(120)).max(px(24));
        let model = RECT {
            left: chevron.left - px(6) - mw,
            top: 0,
            right: w,
            bottom: h,
        };
        let wave = rect(model.left - gap - px(28), 0, px(28), h);
        let text_left = spark.right + gap;
        let text_w = (wave.left - gap - text_left).max(px(24));
        (rect(text_left, 0, text_w, h), wave, model, chevron)
    } else if mode == NotchMode::Listen || mode == NotchMode::Work {
        let text_left = spark.right + px(8);
        let text_w = (w - px(12) - text_left).max(px(8));
        (
            rect(text_left, 0, text_w, h),
            RECT::default(),
            RECT::default(),
            RECT::default(),
        )
    } else {
        (
            RECT::default(),
            RECT::default(),
            RECT::default(),
            RECT::default(),
        )
    };
    Geom {
        mode,
        size: (w, size_h),
        pill: RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        },
        spark,
        text: text_rc,
        wave,
        model,
        chevron,
        caption_rc,
        body,
        model_name,
        caption,
        busy,
    }
}

fn rest_geom() -> Geom {
    let dpi = paint::dpi_at(None);
    let w = scale(theme::NOTCH_REST_W, dpi);
    let h = scale(theme::NOTCH_REST_H, dpi);
    let s = scale(18, dpi);
    Geom {
        mode: NotchMode::Rest,
        size: (w, h),
        pill: RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        },
        spark: rect((w - s) / 2, (h - s) / 2, s, s),
        text: RECT::default(),
        wave: RECT::default(),
        model: RECT::default(),
        chevron: RECT::default(),
        caption_rc: RECT::default(),
        body: String::new(),
        model_name: String::new(),
        caption: String::new(),
        busy: AGENT_ACTIVE.load(Ordering::SeqCst),
    }
}

fn measure_notch(
    hwnd: HWND,
    model_px: i32,
    body_px: i32,
    cap_px: i32,
    model: &str,
    body: &str,
    caption: &str,
) -> (i32, i32, i32) {
    unsafe {
        let dc = GetDC(Some(hwnd));
        if dc.is_invalid() {
            return (model_px * 8, body_px * 8, cap_px * 12);
        }
        let measure = |px: i32, weight: Weight, s: &str| {
            if s.is_empty() {
                return 0;
            }
            let f = notch_font(px, weight, geist_covers(s));
            let _s = paint::select(dc, f.0);
            paint::measure(dc, s, 0, DT_SINGLELINE).0
        };
        let model_w = measure(model_px, Weight::Medium, model);
        let body_w = measure(body_px, Weight::Medium, body);
        let cap_w = if caption.is_empty() {
            0
        } else {
            measure(cap_px, Weight::Regular, caption) + cap_px * 2
        };
        ReleaseDC(Some(hwnd), dc);
        (model_w, body_w, cap_w)
    }
}

fn draw_spark(hdc: HDC, r: RECT, dpi: u32) {
    let f = notch_font(scale(16, dpi), Weight::Medium, true);
    let _f = paint::select(hdc, f.0);
    paint::text(
        hdc,
        r,
        "*",
        theme::NOTCH_ORANGE,
        DT_SINGLELINE | DT_VCENTER | DT_CENTER,
    );
}

fn draw_bars(hdc: HDC, hit: RECT, dpi: u32) {
    let px = |v| scale(v, dpi);
    let h = px(14);
    let top = (hit.top + hit.bottom - h) / 2;
    let inset = px(4);
    let area = RECT {
        left: hit.left + inset,
        top,
        right: hit.right - inset,
        bottom: top + h,
    };
    let width = (area.right - area.left).max(8);
    let gap = px(2).max(1);
    let bar_w = ((width - 3 * gap) / 4).max(1);
    let fracs = [5, 12, 7, 10];
    let mid = (area.top + area.bottom) / 2;
    let mut x = area.left + (width - (4 * bar_w + 3 * gap)) / 2;
    for frac in fracs {
        let bh = (h * frac / 12).max(2);
        let bar = RECT {
            left: x,
            top: mid - bh / 2,
            right: x + bar_w,
            bottom: mid - bh / 2 + bh,
        };
        paint::round_rect(hdc, bar, bar_w / 2, Some(theme::NOTCH_ORANGE), None);
        x += bar_w + gap;
    }
}

fn draw_chevron(hdc: HDC, r: RECT, dpi: u32) {
    let pen = paint::pen(scale(1, dpi).max(1), theme::NOTCH_TEXT);
    let _p = paint::select(hdc, pen.0);
    let mid = (r.left + r.right) / 2;
    unsafe {
        let _ = MoveToEx(hdc, r.left, r.top, None);
        let _ = LineTo(hdc, mid, r.bottom);
        let _ = MoveToEx(hdc, mid, r.bottom, None);
        let _ = LineTo(hdc, r.right, r.top);
    }
}

fn paint_notch(hwnd: HWND) {
    let g = geom(hwnd);
    let dpi = paint::dpi_at(None);
    let px = |v| scale(v, dpi);
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        {
            let key = paint::brush(COLOR_KEY);
            FillRect(hdc, &ps.rcPaint, HBRUSH(key.0.0));
        }
        let radius = (g.pill.bottom - g.pill.top) / 2;
        paint::round_rect(hdc, g.pill, radius, Some(theme::NOTCH_FILL), None);
        draw_spark(hdc, g.spark, dpi);
        match g.mode {
            NotchMode::Rest => {}
            NotchMode::Listen | NotchMode::Work => {
                let f = notch_font(px(13), Weight::Medium, geist_covers(&g.body));
                let _f = paint::select(hdc, f.0);
                paint::text(hdc, g.text, &g.body, theme::NOTCH_TEXT, ONE_LINE);
            }
            NotchMode::Bar => {
                draw_bars(hdc, g.wave, dpi);
                {
                    let label_rc = RECT {
                        left: g.model.left,
                        top: g.model.top,
                        right: g.chevron.left - px(4),
                        bottom: g.model.bottom,
                    };
                    let f = notch_font(px(12), Weight::Medium, geist_covers(&g.model_name));
                    let _f = paint::select(hdc, f.0);
                    paint::text(hdc, label_rc, &g.model_name, theme::NOTCH_TEXT, ONE_LINE);
                }
                draw_chevron(hdc, g.chevron, dpi);
                if notch_edit().is_none() {
                    // No EDIT (it could not be made): show at least the hint.
                    let f = notch_font(px(14), Weight::Regular, true);
                    let _f = paint::select(hdc, f.0);
                    paint::text(hdc, g.text, NOTCH_HINT, theme::NOTCH_PLACEHOLDER, ONE_LINE);
                }
            }
        }
        if g.caption_rc.bottom > g.caption_rc.top && !g.caption.is_empty() {
            let f = notch_font(px(10), Weight::Regular, geist_covers(&g.caption));
            let _f = paint::select(hdc, f.0);
            let tw = paint::measure(hdc, &g.caption, 0, DT_SINGLELINE).0;
            let pad = px(6);
            let cw = tw + pad * 2;
            let r = RECT {
                left: (g.caption_rc.right - cw).max(g.caption_rc.left),
                top: g.caption_rc.top,
                right: g.caption_rc.right,
                bottom: g.caption_rc.bottom,
            };
            let cr = (r.bottom - r.top) / 2;
            paint::round_rect(hdc, r, cr, Some(theme::NOTCH_FILL), None);
            paint::text(
                hdc,
                r,
                &g.caption,
                theme::NOTCH_PLACEHOLDER,
                DT_SINGLELINE | DT_VCENTER | DT_CENTER,
            );
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

/// Whether `h` belongs to OpenDive itself (the notch, tray, a box).
fn is_ours(h: HWND) -> bool {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(h, Some(&mut pid));
        pid != 0 && pid == GetCurrentProcessId()
    }
}

/// An ordinary app window the keyboard can go back to: there, shown, not
/// minimized, titled, not a tool window, not cloaked, not the taskbar, not ours.
fn app_window(h: HWND) -> bool {
    unsafe {
        if h.is_invalid()
            || !IsWindow(Some(h)).as_bool()
            || !IsWindowVisible(h).as_bool()
            || IsIconic(h).as_bool()
            || is_ours(h)
            || GetWindowTextLengthW(h) == 0
        {
            return false;
        }
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
        if ex & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0) != 0 || cloaked(h) {
            return false;
        }
        let mut class = [0u16; 64];
        let n = GetClassNameW(h, &mut class).max(0) as usize;
        let class = String::from_utf16_lossy(&class[..n.min(class.len())]);
        class != "Shell_TrayWnd" && class != "Shell_SecondaryTrayWnd"
    }
}

fn cloaked(h: HWND) -> bool {
    let mut v = 0u32;
    unsafe {
        DwmGetWindowAttribute(
            h,
            DWMWA_CLOAKED,
            (&mut v as *mut u32).cast(),
            size_of::<u32>() as u32,
        )
        .is_ok()
            && v != 0
    }
}

/// The front-most ordinary app window, for when the window the bar took the
/// keyboard from is gone or was not an app (the taskbar, our tray).
fn next_app_window() -> Option<HWND> {
    unsafe {
        let mut h = GetTopWindow(None).ok()?;
        for _ in 0..1024 {
            if app_window(h) {
                return Some(h);
            }
            h = GetWindow(h, GW_HWNDNEXT).ok()?;
        }
        None
    }
}

/// Note the window that has the keyboard before the notch takes it. Only an
/// app window counts (not the taskbar after a tray click, not our tray after
/// its menu); otherwise the front-most app gets it back.
fn remember_foreground(hwnd: HWND) {
    let fg = unsafe { GetForegroundWindow() };
    if fg == hwnd {
        return;
    }
    let keep = if app_window(fg) { fg.0 as isize } else { 0 };
    NOTCH_PREV_FG.store(keep, Ordering::SeqCst);
}

/// If the notch has the keyboard, give it back to the app that had it, so
/// a request runs (and types) in that app and not in the notch.
fn give_back_keyboard(hwnd: HWND) {
    unsafe {
        if GetForegroundWindow() != hwnd {
            return;
        }
        // Never leave the focus in a hidden EDIT, even if nothing takes it.
        if let Some(edit) = notch_edit()
            && GetFocus() == edit
        {
            let _ = SetFocus(Some(hwnd));
        }
        let prev = HWND(NOTCH_PREV_FG.swap(0, Ordering::SeqCst) as *mut _);
        let target = if app_window(prev) {
            Some(prev)
        } else {
            next_app_window()
        };
        if let Some(t) = target {
            let _ = SetForegroundWindow(t);
        }
    }
}

/// Clicks go through the notch to the app under it while `on`.
fn set_click_through(hwnd: HWND, on: bool) {
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let t = WS_EX_TRANSPARENT.0 as isize;
        let want = if on { ex | t } else { ex & !t };
        if want != ex {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, want);
        }
    }
}

/// Show the EDIT over the bar's text area, or hide it outside the bar.
fn place_edit(g: &Geom) {
    let Some(edit) = notch_edit() else {
        return;
    };
    unsafe {
        if g.mode != NotchMode::Bar {
            let _ = ShowWindow(edit, SW_HIDE);
            return;
        }
        let font = notch_font(scale(14, paint::dpi_at(None)), Weight::Regular, true);
        let same =
            NOTCH_EDIT_FONT.with(|c| c.borrow().as_ref().is_some_and(|f| Rc::ptr_eq(f, &font)));
        if !same {
            SendMessageW(
                edit,
                WM_SETFONT,
                Some(WPARAM(font.0.0 as usize)),
                Some(LPARAM(0)),
            );
            SendMessageW(
                edit,
                EM_SETMARGINS_MSG,
                Some(WPARAM(EC_LEFT_RIGHT)),
                Some(LPARAM(0)),
            );
            // The old font is let go only once the EDIT stopped using it.
            let old = NOTCH_EDIT_FONT.with(|c| c.borrow_mut().replace(font.clone()));
            drop(old);
        }
        let line = {
            let dc = GetDC(Some(edit));
            if dc.is_invalid() {
                scale(18, paint::dpi_at(None))
            } else {
                let h = {
                    let _s = paint::select(dc, font.0);
                    paint::line_height(dc)
                };
                ReleaseDC(Some(edit), dc);
                h
            }
        };
        let r = g.text;
        let eh = line.clamp(1, (r.bottom - r.top).max(1));
        let top = (r.top + r.bottom - eh) / 2;
        let _ = SetWindowPos(
            edit,
            None,
            r.left,
            top,
            (r.right - r.left).max(1),
            eh,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
}

fn place_notch(hwnd: HWND, activate: bool) {
    let g = geom(hwnd);
    let (x, y) = notch_origin(g.size.0);
    // While a run acts, the agent's clicks must reach the app under the pill.
    set_click_through(hwnd, g.busy && g.mode != NotchMode::Bar);
    if g.mode != NotchMode::Bar && !NOTCH_IN_MENU.load(Ordering::SeqCst) {
        give_back_keyboard(hwnd);
    }
    let flags = if activate {
        SWP_SHOWWINDOW
    } else {
        SWP_SHOWWINDOW | SWP_NOACTIVATE
    };
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            g.size.0.max(1),
            g.size.1.max(1),
            flags,
        );
    }
    place_edit(&g);
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, true);
    }
}

fn edit_text(edit: HWND) -> String {
    unsafe {
        let n = GetWindowTextLengthW(edit).max(0) as usize;
        if n == 0 {
            return String::new();
        }
        let mut buf = vec![0u16; n + 1];
        GetWindowTextW(edit, &mut buf);
        from_wide(&buf)
    }
}

fn notch_expanded() -> bool {
    NOTCH.lock().ok().map(|n| n.expanded).unwrap_or(false)
}

fn begin_edit(hwnd: HWND) {
    remember_foreground(hwnd);
    let (_, listening, working) = overlay_flags();
    if let Ok(mut n) = NOTCH.lock() {
        n.saw_listen = listening;
        n.saw_work = working;
        n.expanded = true;
    }
    place_notch(hwnd, true);
    unsafe {
        let _ = SetForegroundWindow(hwnd);
        if let Some(edit) = notch_edit() {
            let _ = SetFocus(Some(edit));
            let n = GetWindowTextLengthW(edit).max(0) as usize;
            SendMessageW(edit, EM_SETSEL, Some(WPARAM(n)), Some(LPARAM(n as isize)));
        }
    }
}

fn collapse_notch(hwnd: HWND) {
    if let Ok(mut n) = NOTCH.lock() {
        n.expanded = false;
    }
    place_notch(hwnd, false);
}

fn submit_notch(hwnd: HWND) {
    if !notch_expanded() {
        return;
    }
    let Some(edit) = notch_edit() else {
        return;
    };
    let text = flat_line(&edit_text(edit));
    if text.is_empty() {
        return;
    }
    unsafe {
        let _ = SetWindowTextW(edit, PCWSTR::null());
    }
    // Collapsing hands the keyboard back first, so the run acts in that app.
    collapse_notch(hwnd);
    send(TrayCmd::Submit(text));
}

/// Esc in the bar closes it, and stops a running request.
fn escape_notch(hwnd: HWND) {
    let busy = overlay_flags().2;
    collapse_notch(hwnd);
    if busy {
        send(TrayCmd::Stop);
    }
}

/// After a popup menu (which makes the notch the foreground window): the
/// bar keeps the keyboard, anything else gives it back.
fn after_popup(hwnd: HWND) {
    if notch_expanded() {
        if let Some(edit) = notch_edit() {
            unsafe {
                let _ = SetFocus(Some(edit));
            }
        }
    } else {
        give_back_keyboard(hwnd);
    }
}

/// The EDIT's procedure: Enter submits, Esc closes, Ctrl+A selects all, and
/// the hint shows while it is empty (no common-controls v6 cue banner here).
unsafe extern "system" fn notch_edit_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let parent = HWND(NOTCH_HWND.load(Ordering::SeqCst) as *mut _);
    match msg {
        WM_KEYDOWN if wp.0 == VK_RETURN.0 as usize => {
            submit_notch(parent);
            return LRESULT(0);
        }
        WM_KEYDOWN if wp.0 == VK_ESCAPE.0 as usize => {
            escape_notch(parent);
            return LRESULT(0);
        }
        WM_KEYDOWN if wp.0 == 'A' as usize && unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0 => {
            unsafe {
                SendMessageW(h, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
            }
            return LRESULT(0);
        }
        // The characters Enter, Esc and Ctrl+A would type: no beep.
        WM_CHAR if matches!(wp.0, 0x01 | 0x0A | 0x0D | 0x1B) => return LRESULT(0),
        _ => {}
    }
    let orig = NOTCH_EDIT_PROC.load(Ordering::SeqCst);
    if orig == 0 {
        return unsafe { DefWindowProcW(h, msg, wp, lp) };
    }
    // SAFETY: `orig` is the EDIT class procedure GWLP_WNDPROC returned.
    let orig: WNDPROC = unsafe { std::mem::transmute::<isize, WNDPROC>(orig) };
    let r = unsafe { CallWindowProcW(orig, h, msg, wp, lp) };
    if msg == WM_PAINT && unsafe { GetWindowTextLengthW(h) } == 0 {
        draw_edit_hint(h);
    }
    r
}

fn draw_edit_hint(h: HWND) {
    unsafe {
        let dc = GetDC(Some(h));
        if dc.is_invalid() {
            return;
        }
        let font = HGDIOBJ(SendMessageW(h, WM_GETFONT, None, None).0 as *mut _);
        let mut rc = RECT::default();
        let _ = GetClientRect(h, &mut rc);
        let hid = HideCaret(Some(h)).is_ok();
        {
            let _s = (!font.is_invalid()).then(|| paint::select(dc, font));
            paint::text(dc, rc, NOTCH_HINT, theme::NOTCH_PLACEHOLDER, ONE_LINE);
        }
        if hid {
            let _ = ShowCaret(Some(h));
        }
        ReleaseDC(Some(h), dc);
    }
}

fn pt_in(r: RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn lp_xy(lp: LPARAM) -> (i32, i32) {
    let x = (lp.0 & 0xFFFF) as i16 as i32;
    let y = ((lp.0 >> 16) & 0xFFFF) as i16 as i32;
    (x, y)
}

/// Only a left click that opens or uses the command bar activates the notch;
/// the listening pill, the talk bars and a right click leave the keyboard
/// where it is.
fn notch_mouse_activate(hwnd: HWND, lp: LPARAM) -> bool {
    remember_foreground(hwnd);
    let button = ((lp.0 as usize >> 16) & 0xFFFF) as u32;
    if button != WM_LBUTTONDOWN {
        return false;
    }
    let g = geom(hwnd);
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
        let _ = ScreenToClient(hwnd, &mut p);
    }
    let opens = match g.mode {
        NotchMode::Rest | NotchMode::Work => true,
        NotchMode::Bar => !pt_in(g.wave, p.x, p.y),
        NotchMode::Listen => false,
    };
    if opens {
        NOTCH_SELF_ACTIVATE.store(true, Ordering::SeqCst);
    }
    opens
}

fn on_notch_click(hwnd: HWND, x: i32, y: i32) {
    let g = geom(hwnd);
    match g.mode {
        NotchMode::Listen => send(TrayCmd::ToggleTalk),
        NotchMode::Bar => {
            if pt_in(g.wave, x, y) {
                collapse_notch(hwnd);
                send(TrayCmd::ToggleTalk);
            } else if pt_in(g.model, x, y) {
                show_providers(hwnd, g.model);
            } else if let Some(edit) = notch_edit() {
                unsafe {
                    let _ = SetFocus(Some(edit));
                }
            }
        }
        NotchMode::Rest | NotchMode::Work => begin_edit(hwnd),
    }
}

const ID_PRESET: usize = 300;

fn show_providers(hwnd: HWND, anchor: RECT) {
    let current = NOTCH
        .lock()
        .ok()
        .map(|n| n.provider.clone())
        .unwrap_or_default();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        for (i, (label, spec)) in PRESETS.iter().enumerate() {
            append(menu, ID_PRESET + i, label, current == *spec);
        }
        let mut wr = RECT::default();
        let _ = GetWindowRect(hwnd, &mut wr);
        NOTCH_SELF_ACTIVATE.store(true, Ordering::SeqCst);
        NOTCH_IN_MENU.store(true, Ordering::SeqCst);
        let _ = SetForegroundWindow(hwnd);
        let id = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            wr.left + anchor.left,
            wr.top + anchor.bottom + 4,
            None,
            hwnd,
            None,
        )
        .0 as usize;
        NOTCH_IN_MENU.store(false, Ordering::SeqCst);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        if let Some((_, spec)) = id.checked_sub(ID_PRESET).and_then(|i| PRESETS.get(i)) {
            send(TrayCmd::SetProvider((*spec).to_string()));
        }
    }
    after_popup(hwnd);
}

unsafe extern "system" fn notch_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            paint_notch(hwnd);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_NOTCH => {
            place_notch(hwnd, false);
            LRESULT(0)
        }
        WM_NOTCH_FOCUS => {
            begin_edit(hwnd);
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => {
            let ma = if notch_mouse_activate(hwnd, lp) {
                MA_ACTIVATE
            } else {
                MA_NOACTIVATE
            };
            LRESULT(ma as isize)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = lp_xy(lp);
            on_notch_click(hwnd, x, y);
            NOTCH_SELF_ACTIVATE.store(false, Ordering::SeqCst);
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            NOTCH_SELF_ACTIVATE.store(true, Ordering::SeqCst);
            NOTCH_IN_MENU.store(true, Ordering::SeqCst);
            show_menu(hwnd);
            NOTCH_IN_MENU.store(false, Ordering::SeqCst);
            NOTCH_SELF_ACTIVATE.store(false, Ordering::SeqCst);
            after_popup(hwnd);
            LRESULT(0)
        }
        WM_NOTCH_GIVE_BACK => {
            if !notch_expanded() {
                // Not the bar's doing, so the remembered window is stale:
                // the front-most app gets the keyboard.
                NOTCH_PREV_FG.store(0, Ordering::SeqCst);
                give_back_keyboard(hwnd);
            }
            LRESULT(0)
        }
        // Right-click already opened the tray menu on WM_RBUTTONUP.
        WM_CONTEXTMENU => LRESULT(0),
        WM_KEYDOWN => {
            if wp.0 == VK_ESCAPE.0 as usize {
                escape_notch(hwnd);
            }
            LRESULT(0)
        }
        WM_SETFOCUS => {
            if notch_expanded()
                && let Some(edit) = notch_edit()
            {
                unsafe {
                    let _ = SetFocus(Some(edit));
                }
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            if wp.0 & 0xFFFF == 0 {
                // Clicked away (WA_INACTIVE): close the bar, keeping its
                // text. Deferred, so it never fights the window being activated.
                NOTCH_SELF_ACTIVATE.store(false, Ordering::SeqCst);
                if notch_expanded() {
                    if let Ok(mut n) = NOTCH.lock() {
                        n.expanded = false;
                    }
                    unsafe {
                        let _ = PostMessageW(Some(hwnd), WM_NOTCH, WPARAM(0), LPARAM(0));
                    }
                }
            } else if !NOTCH_SELF_ACTIVATE.swap(false, Ordering::SeqCst) && !notch_expanded() {
                // Windows picked the notch as the next window (say, after a
                // confirmation box closed). A run would type into it.
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_NOTCH_GIVE_BACK, WPARAM(0), LPARAM(0));
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_COMMAND => {
            let id = (wp.0 & 0xFFFF) as i32;
            let code = ((wp.0 >> 16) & 0xFFFF) as u32;
            if id == ID_NOTCH_EDIT
                && code == EN_CHANGE
                && let Some(edit) = notch_edit()
            {
                // Repaint all of it, so the hint shows or goes at once.
                unsafe {
                    let _ = InvalidateRect(Some(edit), None, true);
                }
            }
            LRESULT(0)
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wp.0 as *mut _);
            unsafe {
                SetTextColor(hdc, COLORREF(theme::NOTCH_TEXT.colorref()));
                SetBkColor(hdc, COLORREF(theme::NOTCH_FILL.colorref()));
            }
            LRESULT(NOTCH_FILL_BRUSH.load(Ordering::SeqCst))
        }
        WM_SETTINGCHANGE | WM_DISPLAYCHANGE | WM_DPICHANGED => {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_NOTCH, WPARAM(0), LPARAM(0));
            }
            if msg == WM_DPICHANGED {
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
            }
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn create_notch() {
    let class = register("OpenDiveNotch", Some(notch_proc), WNDCLASS_STYLES(0));
    unsafe {
        let inst = GetModuleHandleW(None).unwrap_or_default();
        // No WS_EX_TRANSPARENT: the pill must receive clicks (it is turned
        // on only while a run acts). No WS_EX_NOACTIVATE: the command bar
        // must take the keyboard; WM_MOUSEACTIVATE keeps every other click
        // from activating it.
        let Ok(h) = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            PCWSTR(class.as_ptr()),
            PCWSTR::null(),
            WS_POPUP | WS_CLIPCHILDREN,
            0,
            0,
            10,
            10,
            None,
            None,
            Some(inst.into()),
            None,
        ) else {
            return;
        };
        let _ = SetLayeredWindowAttributes(h, COLORREF(COLOR_KEY.colorref()), 255, LWA_COLORKEY);
        let _ = SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE);
        let brush = paint::brush(theme::NOTCH_FILL);
        NOTCH_FILL_BRUSH.store(brush.0.0 as isize, Ordering::SeqCst);
        std::mem::forget(brush);
        let edit_class = wide("EDIT");
        if let Ok(edit) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(edit_class.as_ptr()),
            PCWSTR::null(),
            WS_CHILD | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            0,
            0,
            10,
            10,
            Some(h),
            Some(HMENU(ID_NOTCH_EDIT as isize as *mut _)),
            Some(inst.into()),
            None,
        ) {
            SendMessageW(
                edit,
                EM_SETLIMITTEXT,
                Some(WPARAM(NOTCH_MAX_CHARS)),
                Some(LPARAM(0)),
            );
            let orig = SetWindowLongPtrW(edit, GWLP_WNDPROC, notch_edit_proc as *const () as isize);
            if orig != 0 {
                NOTCH_EDIT_PROC.store(orig, Ordering::SeqCst);
                NOTCH_EDIT.store(edit.0 as isize, Ordering::SeqCst);
            } else {
                let _ = DestroyWindow(edit);
            }
        }
        NOTCH_HWND.store(h.0 as isize, Ordering::SeqCst);
        place_notch(h, false);
        let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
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
        append(menu, 31, "Settings…", false);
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
            ID_ASK => Some(TrayCmd::FocusNotch),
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
                WM_LBUTTONUP => send(TrayCmd::FocusNotch),
                WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            unsafe {
                let nid = icon_data(hwnd);
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                let n = NOTCH_HWND.swap(0, Ordering::SeqCst);
                if n != 0 {
                    let _ = DestroyWindow(HWND(n as *mut _));
                }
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
    create_notch();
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
