//! "OpenDive — API keys": a small modeless window with one card per vendor
//! (`keycheck::KEY_VENDORS`). Each card says where the key comes from, takes
//! a new key in a masked field, and has Save, Remove and Test. Keys go to
//! Windows Credential Manager through `creds`; a test runs on a background
//! thread and its verdict shows on the card in green or red.
//!
//! Plain Win32 and GDI like `ui.rs`: standard EDIT controls, owner-drawn
//! buttons, Geist from `paint`, light or dark like Windows, per-monitor DPI
//! (rebuilt on WM_DPICHANGED), a vertical scroll bar when the screen is too
//! short. The window runs on its own thread with its own message loop.

use std::cell::RefCell;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DRAW_TEXT_FORMAT, DT_CENTER,
    DT_END_ELLIPSIS, DT_LEFT, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DeleteDC, EndPaint, FillRect,
    GetDC, HBRUSH, HDC, HGDIOBJ, InvalidateRect, MapWindowPoints, PAINTSTRUCT, ReleaseDC, SRCCOPY,
    SetBkColor, SetTextColor,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, EM_SETCUEBANNER, EM_SETLIMITTEXT, EM_SETPASSWORDCHAR, ODS_DISABLED, ODS_FOCUS,
    ODS_SELECTED, SetScrollInfo,
};
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForWindow, GetSystemMetricsForDpi,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetFocus, SetFocus, VK_ESCAPE, VK_RETURN, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, PCWSTR};

use super::paint::{self, Obj, Weight};
use super::{creds, from_wide, wide};
use crate::config::Config;
use crate::keycheck::{self, KEY_VENDORS, KeyStatus};
use crate::theme::{self, Palette, Rgb, geist_covers, scale};

const CLASS: &str = "OpenDiveSettings";
const TITLE: &str = "OpenDive \u{2014} API keys";
const HEADING: &str = "API keys";
const SUBTITLE: &str = "Paste a key and press Save. Test makes one small request to check it.";
const FOOTER: &str = "Keys are kept in Windows Credential Manager on this PC.";

/// A test finished: lParam is a `Box<TestDone>`.
const WM_TEST_DONE: u32 = WM_APP + 21;
/// Control ids: row `i` uses `ID_BASE + 10 * i` plus one of the offsets.
const ID_BASE: i32 = 1000;
const K_EDIT: i32 = 0;
const K_SAVE: i32 = 1;
const K_REMOVE: i32 = 2;
const K_TEST: i32 = 3;

/// The open window: 0 none, -1 being created, else its HWND.
static SETTINGS_HWND: AtomicIsize = AtomicIsize::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tone {
    Neutral,
    Good,
    Bad,
}

/// What a card says; outlives rebuilds for DPI or theme changes.
struct Row {
    vendor: &'static str,
    label: &'static str,
    /// The environment variable the key comes from (editing is then off).
    env: Option<&'static str>,
    saved: bool,
    result: Option<(String, Tone)>,
    testing: bool,
}

impl Row {
    fn status(&self) -> String {
        match self.env {
            Some(e) => format!("From {e}"),
            None if self.saved => "Saved".into(),
            None => "Not set".into(),
        }
    }
}

/// Where one card's parts go, in content pixels (before scrolling).
struct Card {
    card: RECT,
    line: RECT,
    field: RECT,
    edit: RECT,
    save: RECT,
    remove: RECT,
    test: RECT,
}

struct Layout {
    width: i32,
    content_h: i32,
    title: RECT,
    subtitle: RECT,
    cards: Vec<Card>,
    footer: RECT,
}

/// Fonts, brushes, geometry and child windows at one DPI and theme.
struct Ui {
    pal: &'static Palette,
    dark: bool,
    dpi: u32,
    title_font: Obj,
    body_font: Obj,
    label_font: Obj,
    small_font: Obj,
    small_font_fallback: Obj,
    /// Kept alive for the EDIT controls, which use it.
    _edit_font: Obj,
    button_font: Obj,
    field_brush: Obj,
    lay: Layout,
    edits: Vec<HWND>,
    buttons: Vec<[HWND; 3]>,
    scroll: i32,
}

struct TestDone {
    row: usize,
    text: String,
    tone: Tone,
}

type OnSaved = Box<dyn Fn(&str) + Send>;

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
    static ROWS: RefCell<Vec<Row>> = const { RefCell::new(Vec::new()) };
    static ON_SAVED: RefCell<Option<OnSaved>> = const { RefCell::new(None) };
}

/// Run `f` on the window's state if it is there and not being changed.
/// Never call Win32 functions that send messages to the window inside `f`.
fn with_ui<R>(f: impl FnOnce(&Ui) -> R) -> Option<R> {
    UI.with(|c| c.try_borrow().ok().and_then(|g| g.as_ref().map(f)))
}

fn with_ui_mut<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    UI.with(|c| c.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

fn with_rows<R>(f: impl FnOnce(&mut Vec<Row>) -> R) -> Option<R> {
    ROWS.with(|c| c.try_borrow_mut().ok().map(|mut g| f(&mut g)))
}

/// Open the API keys window, or bring it to the front if it is already open.
/// It runs on its own thread, so this returns at once. `on_saved` is called
/// (on that thread) with the vendor id after a key is saved.
pub fn open_settings(on_saved: Box<dyn Fn(&str) + Send>) {
    loop {
        let h = SETTINGS_HWND.load(Ordering::SeqCst);
        if h == -1 {
            return; // Being created right now.
        }
        if h != 0 {
            let hwnd = HWND(h as *mut _);
            unsafe {
                if IsWindow(Some(hwnd)).as_bool() {
                    if IsIconic(hwnd).as_bool() {
                        let _ = ShowWindowAsync(hwnd, SW_RESTORE);
                    }
                    let _ = SetForegroundWindow(hwnd);
                    return;
                }
            }
        }
        if SETTINGS_HWND
            .compare_exchange(h, -1, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            break;
        }
    }
    let spawned = std::thread::Builder::new()
        .name("opendive-settings".into())
        .spawn(move || run_window(on_saved));
    if spawned.is_err() {
        SETTINGS_HWND.store(0, Ordering::SeqCst);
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

fn shift(r: RECT, dy: i32) -> RECT {
    RECT {
        top: r.top - dy,
        bottom: r.bottom - dy,
        ..r
    }
}

/// The window behind the cards: a soft grey in light mode, near black in dark.
fn window_bg(pal: &Palette, dark: bool) -> Rgb {
    if dark { pal.background } else { pal.muted }
}

/// The palette has no green; these match its tone (Tailwind green 700/400).
fn good(dark: bool) -> Rgb {
    if dark {
        Rgb(0x4a, 0xde, 0x80)
    } else {
        Rgb(0x15, 0x80, 0x3d)
    }
}

fn tone_color(ui: &Ui, t: Tone) -> Rgb {
    match t {
        Tone::Neutral => ui.pal.muted_foreground,
        Tone::Good => good(ui.dark),
        Tone::Bad => ui.pal.recording,
    }
}

fn layout(dpi: u32, rows: usize, edit_h: i32) -> Layout {
    let px = |v| scale(v, dpi);
    let width = px(620);
    let pad = px(28);
    let inner = width - 2 * pad;
    let title = rect(pad, px(24), inner, px(28));
    let subtitle = rect(pad, px(54), inner, px(20));
    let mut y = px(92);
    let (card_h, gap) = (px(96), px(12));
    let mut cards = Vec::with_capacity(rows);
    for _ in 0..rows {
        let card = rect(pad, y, inner, card_h);
        let (l, r) = (card.left + px(18), card.right - px(18));
        let line = rect(l, y + px(14), r - l, px(22));
        let (by, bh) = (y + px(46), px(34));
        let test = rect(r - px(64), by, px(64), bh);
        let remove = rect(test.left - px(8) - px(80), by, px(80), bh);
        let save = rect(remove.left - px(8) - px(68), by, px(68), bh);
        let field = RECT {
            left: l,
            top: by,
            right: save.left - px(12),
            bottom: by + bh,
        };
        let edit = rect(
            field.left + px(12),
            by + (bh - edit_h) / 2,
            (field.right - field.left) - px(24),
            edit_h,
        );
        cards.push(Card {
            card,
            line,
            field,
            edit,
            save,
            remove,
            test,
        });
        y += card_h + gap;
    }
    let footer = rect(pad, y + px(4), inner, px(20));
    Layout {
        width,
        content_h: footer.bottom + px(24),
        title,
        subtitle,
        cards,
        footer,
    }
}

fn register_class() -> Vec<u16> {
    let name = wide(CLASS);
    unsafe {
        let inst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(settings_proc),
            hInstance: inst.into(),
            lpszClassName: PCWSTR(name.as_ptr()),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        // Fails harmlessly when the class is already registered.
        RegisterClassW(&wc);
    }
    name
}

/// The OpenDive icon (resource 1), shared and owned by the system.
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

fn child(
    parent: HWND,
    class: &str,
    text: &str,
    style: WINDOW_STYLE,
    r: RECT,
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
            WS_CHILD | style,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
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
            Some(LPARAM(0)),
        );
        h
    }
}

/// Fonts, layout and child controls for `dpi` and the current theme.
/// Children are placed for scroll position 0.
fn create_ui(hwnd: HWND, dpi: u32) -> Ui {
    let dark = paint::dark_mode();
    let pal = theme::palette(dark);
    let px = |v| scale(v, dpi);
    let title_font = paint::font(px(20), Weight::Medium, true);
    let body_font = paint::font(px(13), Weight::Regular, true);
    let label_font = paint::font(px(14), Weight::Medium, true);
    let small_font = paint::font(px(12), Weight::Regular, true);
    let small_font_fallback = paint::font(px(12), Weight::Regular, false);
    let edit_font = paint::font(px(14), Weight::Regular, true);
    let button_font = paint::font(px(13), Weight::Medium, true);
    let edit_h = unsafe {
        let dc = GetDC(None);
        let h = {
            let _s = paint::select(dc, edit_font.0);
            paint::line_height(dc)
        };
        ReleaseDC(None, dc);
        h
    };
    // (env, testing) per row, copied so no borrow is held while creating.
    let flags: Vec<(bool, bool)> =
        with_rows(|rows| rows.iter().map(|r| (r.env.is_some(), r.testing)).collect())
            .unwrap_or_default();
    let lay = layout(dpi, flags.len(), edit_h);
    let cue = wide("Paste a new key");
    let mut edits = Vec::with_capacity(flags.len());
    let mut buttons = Vec::with_capacity(flags.len());
    for (i, (card, &(env, testing))) in lay.cards.iter().zip(flags.iter()).enumerate() {
        let id = ID_BASE + 10 * i as i32;
        let mut es =
            WS_TABSTOP | WINDOW_STYLE(ES_PASSWORD as u32) | WINDOW_STYLE(ES_AUTOHSCROLL as u32);
        if env {
            es |= WS_DISABLED; // Hidden too: the key is set elsewhere.
        } else {
            es |= WS_VISIBLE;
        }
        let edit = child(hwnd, "EDIT", "", es, card.edit, id + K_EDIT, edit_font.0);
        unsafe {
            SendMessageW(edit, EM_SETLIMITTEXT, Some(WPARAM(4000)), Some(LPARAM(0)));
            SendMessageW(
                edit,
                EM_SETPASSWORDCHAR,
                Some(WPARAM(0x2022)),
                Some(LPARAM(0)),
            );
            // Shown only with Common Controls 6; harmless otherwise.
            SendMessageW(
                edit,
                EM_SETCUEBANNER,
                Some(WPARAM(0)),
                Some(LPARAM(cue.as_ptr() as isize)),
            );
        }
        let owner = WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32);
        let off = if env { WS_DISABLED } else { WINDOW_STYLE(0) };
        let save = child(
            hwnd,
            "BUTTON",
            "Save",
            owner | off,
            card.save,
            id + K_SAVE,
            button_font.0,
        );
        let remove = child(
            hwnd,
            "BUTTON",
            "Remove",
            owner | off,
            card.remove,
            id + K_REMOVE,
            button_font.0,
        );
        let busy = if testing {
            WS_DISABLED
        } else {
            WINDOW_STYLE(0)
        };
        let test = child(
            hwnd,
            "BUTTON",
            "Test",
            owner | busy,
            card.test,
            id + K_TEST,
            button_font.0,
        );
        edits.push(edit);
        buttons.push([save, remove, test]);
    }
    Ui {
        pal,
        dark,
        dpi,
        title_font,
        body_font,
        label_font,
        small_font,
        small_font_fallback,
        _edit_font: edit_font,
        button_font,
        field_brush: paint::brush(pal.background),
        lay,
        edits,
        buttons,
        scroll: 0,
    }
}

/// Title bar colours to match (Windows 11; older Windows ignores them).
fn apply_theme(hwnd: HWND, pal: &Palette, dark: bool) {
    unsafe {
        let on = BOOL::from(dark);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            std::ptr::from_ref(&on).cast(),
            size_of::<BOOL>() as u32,
        );
        for (attr, c) in [
            (DWMWA_CAPTION_COLOR, window_bg(pal, dark)),
            (DWMWA_BORDER_COLOR, pal.border),
        ] {
            let c = COLORREF(c.colorref());
            let _ = DwmSetWindowAttribute(
                hwnd,
                attr,
                std::ptr::from_ref(&c).cast(),
                size_of::<COLORREF>() as u32,
            );
        }
    }
}

fn style() -> (WINDOW_STYLE, WINDOW_EX_STYLE) {
    (
        WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN | WS_VSCROLL,
        WINDOW_EX_STYLE(0),
    )
}

enum Place {
    /// Centre on the monitor that holds this point.
    Center(POINT),
    /// Top-left from WM_DPICHANGED's suggested rectangle.
    At(RECT),
}

/// Size the window to its content (taller content scrolls) and place it.
fn fit_window(hwnd: HWND, place: Place) {
    let Some((width, content_h, dpi)) = with_ui(|ui| (ui.lay.width, ui.lay.content_h, ui.dpi))
    else {
        return;
    };
    let px = |v| scale(v, dpi);
    let (st, ex) = style();
    let mut frame = RECT::default();
    unsafe {
        let _ = AdjustWindowRectExForDpi(&mut frame, st, false, ex, dpi);
    }
    let (frame_w, frame_h) = (frame.right - frame.left, frame.bottom - frame.top);
    let anchor = match &place {
        Place::Center(p) => *p,
        Place::At(r) => POINT {
            x: (r.left + r.right) / 2,
            y: (r.top + r.bottom) / 2,
        },
    };
    let work = paint::work_area_at(Some(anchor));
    let (work_w, work_h) = (work.right - work.left, work.bottom - work.top);
    let client_h = content_h.min(work_h - frame_h - px(24)).max(px(200));
    let bar = if content_h > client_h {
        unsafe { GetSystemMetricsForDpi(SM_CXVSCROLL, dpi) }
    } else {
        0
    };
    let (win_w, win_h) = (width + bar + frame_w, client_h + frame_h);
    let (x, y) = match place {
        Place::Center(_) => (
            work.left + (work_w - win_w) / 2,
            (work.top + (work_h - win_h) / 2).max(work.top),
        ),
        Place::At(r) => (r.left, r.top),
    };
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            x,
            y,
            win_w,
            win_h,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    update_scrollbar(hwnd);
}

fn client_height(hwnd: HWND) -> i32 {
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    rc.bottom - rc.top
}

/// Set the scroll bar's range and page for the current size.
fn update_scrollbar(hwnd: HWND) {
    let Some((content_h, pos)) = with_ui(|ui| (ui.lay.content_h, ui.scroll)) else {
        return;
    };
    let page = client_height(hwnd).max(0);
    let si = SCROLLINFO {
        cbSize: size_of::<SCROLLINFO>() as u32,
        fMask: SIF_RANGE | SIF_PAGE | SIF_POS,
        nMin: 0,
        nMax: content_h - 1,
        nPage: page as u32,
        nPos: pos,
        nTrackPos: 0,
    };
    unsafe {
        SetScrollInfo(hwnd, SB_VERT, &si, true);
    }
    scroll_to(hwnd, pos);
}

/// Scroll the content so that `pos` is at the top (clamped).
fn scroll_to(hwnd: HWND, pos: i32) {
    let page = client_height(hwnd);
    let Some((old, new)) = with_ui_mut(|ui| {
        let max = (ui.lay.content_h - page).max(0);
        let new = pos.clamp(0, max);
        let old = ui.scroll;
        ui.scroll = new;
        (old, new)
    }) else {
        return;
    };
    if old == new {
        return;
    }
    let si = SCROLLINFO {
        cbSize: size_of::<SCROLLINFO>() as u32,
        fMask: SIF_POS,
        nPos: new,
        ..Default::default()
    };
    unsafe {
        SetScrollInfo(hwnd, SB_VERT, &si, true);
        ScrollWindowEx(
            hwnd,
            0,
            old - new,
            None,
            None,
            None,
            None,
            SW_SCROLLCHILDREN | SW_INVALIDATE | SW_ERASE,
        );
    }
}

fn scroll_by(hwnd: HWND, dy: i32) {
    if let Some(s) = with_ui(|ui| ui.scroll) {
        scroll_to(hwnd, s + dy);
    }
}

/// Scroll so that a focused child (and its card's label) is in view.
fn ensure_visible(hwnd: HWND, ctl: HWND) {
    unsafe {
        if ctl.is_invalid() || !IsChild(hwnd, ctl).as_bool() {
            return;
        }
        let mut r = RECT::default();
        if GetWindowRect(ctl, &mut r).is_err() {
            return;
        }
        let mut pts = [
            POINT {
                x: r.left,
                y: r.top,
            },
            POINT {
                x: r.right,
                y: r.bottom,
            },
        ];
        MapWindowPoints(None, Some(hwnd), &mut pts);
        let Some(dpi) = with_ui(|ui| ui.dpi) else {
            return;
        };
        let px = |v| scale(v, dpi);
        let h = client_height(hwnd);
        if pts[0].y < px(16) {
            // Show the card's label line above the control too.
            scroll_by(hwnd, pts[0].y - px(16) - px(46));
        } else if pts[1].y > h - px(16) {
            scroll_by(hwnd, pts[1].y - h + px(28));
        }
    }
}

/// Rebuild for a new DPI or theme, keeping typed text and focus.
fn rebuild(hwnd: HWND, dpi: u32, place: Option<Place>) {
    let Some((edits, buttons)) = with_ui(|ui| (ui.edits.clone(), ui.buttons.clone())) else {
        return;
    };
    let focus = unsafe { GetFocus() };
    let mut focused: Option<(usize, usize)> = None;
    for (i, e) in edits.iter().enumerate() {
        if *e == focus {
            focused = Some((i, 0));
        }
        for (k, b) in buttons[i].iter().enumerate() {
            if *b == focus {
                focused = Some((i, k + 1));
            }
        }
    }
    let texts: Vec<String> = edits.iter().map(|e| read_edit(*e)).collect();
    let old = UI.with(|c| c.borrow_mut().take());
    unsafe {
        for (e, bs) in edits.iter().zip(buttons.iter()) {
            let _ = DestroyWindow(*e);
            for b in bs {
                let _ = DestroyWindow(*b);
            }
        }
    }
    // The old fonts and brush are free only now, with their controls gone.
    drop(old);
    let ui = create_ui(hwnd, dpi);
    let (new_edits, new_buttons) = (ui.edits.clone(), ui.buttons.clone());
    let (pal, dark) = (ui.pal, ui.dark);
    UI.with(|c| *c.borrow_mut() = Some(ui));
    for (e, t) in new_edits.iter().zip(texts) {
        if !t.is_empty() {
            let w = wide(&t);
            unsafe {
                let _ = SetWindowTextW(*e, PCWSTR(w.as_ptr()));
            }
            wipe_wide(w);
        }
        wipe(t);
    }
    apply_theme(hwnd, pal, dark);
    match place {
        Some(p) => fit_window(hwnd, p),
        None => update_scrollbar(hwnd),
    }
    if let Some((i, k)) = focused {
        let target = if k == 0 {
            new_edits[i]
        } else {
            new_buttons[i][k - 1]
        };
        unsafe {
            let _ = SetFocus(Some(target));
        }
    }
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

fn read_edit(edit: HWND) -> String {
    unsafe {
        let n = GetWindowTextLengthW(edit).max(0) as usize;
        if n == 0 {
            return String::new();
        }
        let mut buf = vec![0u16; n + 1];
        GetWindowTextW(edit, &mut buf);
        let s = from_wide(&buf);
        wipe_wide(buf);
        s
    }
}

/// Overwrite a copy of a key before it is freed (best effort).
fn wipe(mut s: String) {
    // Zero bytes keep the string valid UTF-8.
    unsafe { s.as_bytes_mut() }.fill(0);
    std::hint::black_box(&s);
}

fn wipe_wide(mut w: Vec<u16>) {
    w.fill(0);
    std::hint::black_box(&w);
}

fn set_result(hwnd: HWND, row: usize, text: impl Into<String>, tone: Tone) {
    let text = text.into();
    with_rows(|rows| {
        if let Some(r) = rows.get_mut(row) {
            r.result = Some((text, tone));
        }
    });
    invalidate_card(hwnd, row);
}

fn invalidate_card(hwnd: HWND, row: usize) {
    if let Some(r) = with_ui(|ui| ui.lay.cards.get(row).map(|c| shift(c.card, ui.scroll))).flatten()
    {
        unsafe {
            let _ = InvalidateRect(Some(hwnd), Some(&r), false);
        }
    }
}

fn row_info(row: usize) -> Option<(&'static str, &'static str, Option<&'static str>, bool)> {
    with_rows(|rows| rows.get(row).map(|r| (r.vendor, r.label, r.env, r.saved))).flatten()
}

fn save(hwnd: HWND, row: usize) {
    let Some((vendor, _, env, _)) = row_info(row) else {
        return;
    };
    let Some(edit) = with_ui(|ui| ui.edits.get(row).copied()).flatten() else {
        return;
    };
    if env.is_some() {
        return;
    }
    let text = read_edit(edit);
    let key = text.trim();
    if key.is_empty() {
        set_result(hwnd, row, "Paste a key first", Tone::Bad);
        wipe(text);
        return;
    }
    let r = creds::write(vendor, key);
    wipe(text);
    match r {
        Ok(()) => {
            unsafe {
                let _ = SetWindowTextW(edit, PCWSTR(wide("").as_ptr()));
            }
            with_rows(|rows| rows[row].saved = true);
            set_result(hwnd, row, "Saved", Tone::Good);
            ON_SAVED.with(|c| {
                if let Ok(g) = c.try_borrow()
                    && let Some(f) = g.as_ref()
                {
                    f(vendor);
                }
            });
        }
        Err(e) => set_result(hwnd, row, e, Tone::Bad),
    }
}

fn remove(hwnd: HWND, row: usize) {
    let Some((vendor, label, env, saved)) = row_info(row) else {
        return;
    };
    if env.is_some() {
        return;
    }
    if !saved {
        set_result(hwnd, row, "No saved key to remove", Tone::Neutral);
        return;
    }
    let text = wide(&format!(
        "Remove the saved {label} key from this PC?\n\nOpenDive can't use {label} until you add a key again."
    ));
    let title = wide(TITLE);
    let yes = unsafe {
        MessageBoxW(
            Some(hwnd),
            PCWSTR(text.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
        ) == IDYES
    };
    if !yes {
        return;
    }
    if creds::delete(vendor) || creds::read(vendor).is_none() {
        with_rows(|rows| rows[row].saved = false);
        set_result(hwnd, row, "Removed", Tone::Neutral);
    } else {
        set_result(hwnd, row, "Couldn't remove the key", Tone::Bad);
    }
}

fn test(hwnd: HWND, row: usize) {
    let Some((vendor, label, _, _)) = row_info(row) else {
        return;
    };
    let Some((edit, button)) =
        with_ui(|ui| Some((*ui.edits.get(row)?, ui.buttons.get(row)?[2]))).flatten()
    else {
        return;
    };
    let busy = with_rows(|rows| std::mem::replace(&mut rows[row].testing, true)).unwrap_or(true);
    if busy {
        return;
    }
    let typed = read_edit(edit);
    let typed = {
        let t = typed.trim().to_string();
        wipe(typed);
        (!t.is_empty()).then_some(t)
    };
    set_result(hwnd, row, "Testing\u{2026}", Tone::Neutral);
    unsafe {
        let _ = EnableWindow(button, false);
    }
    let target = hwnd.0 as isize;
    let spawned = std::thread::Builder::new()
        .name("opendive-keytest".into())
        .spawn(move || {
            let (cfg, _) = Config::load_checked();
            let model = keycheck::test_model_for(vendor, &cfg);
            let key = typed
                .or_else(|| cfg.api_key(vendor))
                .or_else(|| creds::read(vendor));
            let status = match &key {
                Some(k) => keycheck::test_key(vendor, k, &model, &cfg),
                None => KeyStatus::NoKey,
            };
            if let Some(k) = key {
                wipe(k);
            }
            let tone = match status {
                KeyStatus::Working => Tone::Good,
                KeyStatus::NoKey => Tone::Neutral,
                _ => Tone::Bad,
            };
            let done = Box::new(TestDone {
                row,
                text: status.message(label, &model),
                tone,
            });
            let p = Box::into_raw(done);
            let posted = unsafe {
                PostMessageW(
                    Some(HWND(target as *mut _)),
                    WM_TEST_DONE,
                    WPARAM(0),
                    LPARAM(p as isize),
                )
            };
            if posted.is_err() {
                // The window is gone; nobody else will free it.
                drop(unsafe { Box::from_raw(p) });
            }
        });
    if spawned.is_err() {
        with_rows(|rows| rows[row].testing = false);
        set_result(hwnd, row, "Couldn't start the test", Tone::Bad);
        unsafe {
            let _ = EnableWindow(button, true);
        }
    }
}

fn test_done(hwnd: HWND, done: TestDone) {
    with_rows(|rows| {
        if let Some(r) = rows.get_mut(done.row) {
            r.testing = false;
        }
    });
    if let Some(b) = with_ui(|ui| ui.buttons.get(done.row).map(|b| b[2])).flatten() {
        unsafe {
            let _ = EnableWindow(b, true);
        }
    }
    set_result(hwnd, done.row, done.text, done.tone);
}

const ONE_LINE: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_SINGLELINE.0 | DT_VCENTER.0 | DT_LEFT.0);

fn paint_content(hdc: HDC, client: RECT, ui: &Ui, focus: HWND) {
    let pal = ui.pal;
    let px = |v| scale(v, ui.dpi);
    let s = ui.scroll;
    {
        let bg = paint::brush(window_bg(pal, ui.dark));
        unsafe {
            FillRect(hdc, &client, HBRUSH(bg.0.0));
        }
    }
    {
        let _f = paint::select(hdc, ui.title_font.0);
        paint::text(
            hdc,
            shift(ui.lay.title, s),
            HEADING,
            pal.foreground,
            ONE_LINE,
        );
    }
    {
        let _f = paint::select(hdc, ui.body_font.0);
        paint::text(
            hdc,
            shift(ui.lay.subtitle, s),
            SUBTITLE,
            pal.muted_foreground,
            ONE_LINE | DT_END_ELLIPSIS,
        );
    }
    ROWS.with(|c| {
        let Ok(rows) = c.try_borrow() else { return };
        for (i, (row, card)) in rows.iter().zip(ui.lay.cards.iter()).enumerate() {
            let cr = shift(card.card, s);
            if cr.bottom < client.top || cr.top > client.bottom {
                continue;
            }
            paint::round_rect(hdc, cr, px(12), Some(pal.card), Some(pal.border));
            let line = shift(card.line, s);
            let label_w = {
                let _f = paint::select(hdc, ui.label_font.0);
                paint::text(hdc, line, row.label, pal.foreground, ONE_LINE);
                paint::measure(hdc, row.label, 0, DT_SINGLELINE).0
            };
            let status = row.status();
            let status_rc = RECT {
                left: line.left + label_w + px(10),
                ..line
            };
            let status_w = {
                let _f = paint::select(hdc, ui.small_font.0);
                paint::text(hdc, status_rc, &status, pal.muted_foreground, ONE_LINE);
                paint::measure(hdc, &status, 0, DT_SINGLELINE).0
            };
            if let Some((msg, tone)) = &row.result {
                let font = if geist_covers(msg) {
                    &ui.small_font
                } else {
                    &ui.small_font_fallback
                };
                let _f = paint::select(hdc, font.0);
                let r = RECT {
                    left: status_rc.left + status_w + px(16),
                    ..line
                };
                paint::text(
                    hdc,
                    r,
                    msg,
                    tone_color(ui, *tone),
                    DT_SINGLELINE | DT_VCENTER | DT_RIGHT | DT_END_ELLIPSIS,
                );
            }
            let field = shift(card.field, s);
            match row.env {
                Some(env) => {
                    paint::round_rect(hdc, field, px(8), Some(pal.muted), Some(pal.border));
                    let _f = paint::select(hdc, ui.small_font.0);
                    let r = RECT {
                        left: field.left + px(12),
                        right: field.right - px(12),
                        ..field
                    };
                    paint::text(
                        hdc,
                        r,
                        &format!("Set by the {env} environment variable; change it there."),
                        pal.muted_foreground,
                        ONE_LINE | DT_END_ELLIPSIS,
                    );
                }
                None => {
                    let edge = if ui.edits.get(i) == Some(&focus) {
                        pal.muted_foreground
                    } else {
                        pal.input
                    };
                    paint::round_rect(hdc, field, px(8), Some(pal.background), Some(edge));
                }
            }
        }
    });
    let _f = paint::select(hdc, ui.small_font.0);
    paint::text(
        hdc,
        shift(ui.lay.footer, s),
        FOOTER,
        pal.muted_foreground,
        ONE_LINE | DT_END_ELLIPSIS,
    );
}

/// Paint through an off-screen bitmap so scrolling doesn't flicker.
fn on_paint(hwnd: HWND) -> bool {
    with_ui(|ui| unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let (w, h) = (rc.right.max(1), rc.bottom.max(1));
        let mem = CreateCompatibleDC(Some(hdc));
        let bmp = Obj(CreateCompatibleBitmap(hdc, w, h).into());
        if mem.is_invalid() || bmp.0.is_invalid() {
            paint_content(hdc, rc, ui, GetFocus());
        } else {
            {
                let _b = paint::select(mem, bmp.0);
                paint_content(mem, rc, ui, GetFocus());
                let p = ps.rcPaint;
                let _ = BitBlt(
                    hdc,
                    p.left,
                    p.top,
                    p.right - p.left,
                    p.bottom - p.top,
                    Some(mem),
                    p.left,
                    p.top,
                    SRCCOPY,
                );
            }
            let _ = DeleteDC(mem);
        }
        drop(bmp);
        let _ = EndPaint(hwnd, &ps);
    })
    .is_some()
}

/// Save is the filled primary button; Remove and Test are outlined.
fn draw_button(dis: &DRAWITEMSTRUCT, ui: &Ui) {
    let pal = ui.pal;
    let hdc = dis.hDC;
    let r = dis.rcItem;
    let pressed = dis.itemState.0 & ODS_SELECTED.0 != 0;
    let focus = dis.itemState.0 & ODS_FOCUS.0 != 0;
    let disabled = dis.itemState.0 & ODS_DISABLED.0 != 0;
    let kind = (dis.CtlID as i32 - ID_BASE).rem_euclid(10);
    let label = match kind {
        K_SAVE => "Save",
        K_REMOVE => "Remove",
        _ => "Test",
    };
    unsafe {
        let bg = paint::brush(pal.card);
        FillRect(hdc, &r, HBRUSH(bg.0.0));
    }
    let radius = scale(8, ui.dpi);
    let primary = kind == K_SAVE;
    let (fill, edge, ink) = if disabled {
        (pal.muted, Some(pal.border), pal.muted_foreground)
    } else if primary {
        let fill = if pressed {
            pal.muted_foreground
        } else {
            pal.foreground
        };
        (fill, None, pal.background)
    } else {
        let fill = if pressed { pal.muted } else { pal.card };
        let edge = if focus {
            pal.muted_foreground
        } else {
            pal.input
        };
        (fill, Some(edge), pal.foreground)
    };
    paint::round_rect(hdc, r, radius, Some(fill), edge);
    if primary && focus && !disabled {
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

fn loword(v: usize) -> u32 {
    (v & 0xFFFF) as u32
}

fn hiword(v: usize) -> u32 {
    ((v >> 16) & 0xFFFF) as u32
}

unsafe extern "system" fn settings_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let default = || unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    match msg {
        WM_COMMAND => {
            let id = loword(wp.0) as i32;
            let code = hiword(wp.0);
            if id == IDCANCEL.0 {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            } else if id >= ID_BASE {
                let row = ((id - ID_BASE) / 10) as usize;
                match (id - ID_BASE) % 10 {
                    K_EDIT if code == EN_SETFOCUS || code == EN_KILLFOCUS => {
                        invalidate_card(hwnd, row);
                    }
                    K_SAVE if code == BN_CLICKED => save(hwnd, row),
                    K_REMOVE if code == BN_CLICKED => remove(hwnd, row),
                    K_TEST if code == BN_CLICKED => test(hwnd, row),
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_TEST_DONE => {
            if lp.0 != 0 {
                let done = unsafe { Box::from_raw(lp.0 as *mut TestDone) };
                test_done(hwnd, *done);
            }
            LRESULT(0)
        }
        WM_PAINT => {
            if on_paint(hwnd) {
                LRESULT(0)
            } else {
                default()
            }
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_DRAWITEM => {
            let dis = unsafe { &*(lp.0 as *const DRAWITEMSTRUCT) };
            match with_ui(|ui| draw_button(dis, ui)) {
                Some(()) => LRESULT(1),
                None => default(),
            }
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wp.0 as *mut _);
            match with_ui(|ui| unsafe {
                SetTextColor(hdc, COLORREF(ui.pal.foreground.colorref()));
                SetBkColor(hdc, COLORREF(ui.pal.background.colorref()));
                ui.field_brush.0.0 as isize
            }) {
                Some(b) => LRESULT(b),
                None => default(),
            }
        }
        WM_SIZE => {
            update_scrollbar(hwnd);
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = hiword(wp.0) as u16 as i16 as i32;
            if let Some(dpi) = with_ui(|ui| ui.dpi) {
                scroll_by(hwnd, -delta * scale(48, dpi) / WHEEL_DELTA as i32);
            }
            LRESULT(0)
        }
        WM_VSCROLL => {
            let Some((dpi, pos)) = with_ui(|ui| (ui.dpi, ui.scroll)) else {
                return default();
            };
            let page = client_height(hwnd);
            let line = scale(32, dpi);
            let cmd = SCROLLBAR_COMMAND(loword(wp.0) as i32);
            let target = match cmd {
                SB_LINEUP => Some(pos - line),
                SB_LINEDOWN => Some(pos + line),
                SB_PAGEUP => Some(pos - page),
                SB_PAGEDOWN => Some(pos + page),
                SB_TOP => Some(0),
                SB_BOTTOM => Some(i32::MAX / 2),
                SB_THUMBTRACK | SB_THUMBPOSITION => {
                    let mut si = SCROLLINFO {
                        cbSize: size_of::<SCROLLINFO>() as u32,
                        fMask: SIF_TRACKPOS,
                        ..Default::default()
                    };
                    unsafe { GetScrollInfo(hwnd, SB_VERT, &mut si) }
                        .ok()
                        .map(|_| si.nTrackPos)
                }
                _ => None,
            };
            if let Some(t) = target {
                scroll_to(hwnd, t);
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let dpi = loword(wp.0).max(96);
            let suggested = unsafe { *(lp.0 as *const RECT) };
            rebuild(hwnd, dpi, Some(Place::At(suggested)));
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            // Light/dark switched in Windows settings.
            let p = lp.0 as *const u16;
            if !p.is_null() {
                let name = unsafe { PCWSTR(p).to_string() }.unwrap_or_default();
                if name == "ImmersiveColorSet"
                    && let Some((dpi, dark)) = with_ui(|ui| (ui.dpi, ui.dark))
                    && dark != paint::dark_mode()
                {
                    rebuild(hwnd, dpi, None);
                }
            }
            default()
        }
        WM_DESTROY => {
            let _ = SETTINGS_HWND.compare_exchange(
                hwnd.0 as isize,
                0,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => default(),
    }
}

fn run_window(on_saved: OnSaved) {
    paint::load_fonts();
    ON_SAVED.with(|c| *c.borrow_mut() = Some(on_saved));
    ROWS.with(|c| {
        *c.borrow_mut() = KEY_VENDORS
            .iter()
            .map(|&(vendor, label, _)| Row {
                vendor,
                label,
                env: keycheck::env_source(vendor),
                saved: creds::read(vendor).map(wipe).is_some(),
                result: None,
                testing: false,
            })
            .collect()
    });
    let class = register_class();
    let mut cursor = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut cursor);
    }
    // Created hidden on the pointer's monitor (where the tray icon was
    // clicked), so it takes that monitor's DPI; sized once the UI exists.
    let work = paint::work_area_at(Some(cursor));
    let title = wide(TITLE);
    let (st, ex) = style();
    let hwnd = unsafe {
        CreateWindowExW(
            ex,
            PCWSTR(class.as_ptr()),
            PCWSTR(title.as_ptr()),
            st,
            work.left + 40,
            work.top + 40,
            640,
            480,
            None,
            None,
            None,
            None,
        )
    };
    let Ok(hwnd) = hwnd else {
        SETTINGS_HWND.store(0, Ordering::SeqCst);
        cleanup();
        return;
    };
    SETTINGS_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let ui = create_ui(hwnd, dpi);
    let (pal, dark) = (ui.pal, ui.dark);
    UI.with(|c| *c.borrow_mut() = Some(ui));
    apply_theme(hwnd, pal, dark);
    fit_window(hwnd, Place::Center(cursor));
    unsafe {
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
        let first = with_ui(|ui| {
            ui.edits
                .iter()
                .copied()
                .find(|e| IsWindowVisible(*e).as_bool())
                .or_else(|| ui.buttons.first().map(|b| b[2]))
        })
        .flatten();
        if let Some(f) = first {
            let _ = SetFocus(Some(f));
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let ours = msg.hwnd == hwnd || IsChild(hwnd, msg.hwnd).as_bool();
            if ours && msg.message == WM_KEYDOWN {
                let key = msg.wParam.0 as u16;
                if key == VK_ESCAPE.0 {
                    let _ = DestroyWindow(hwnd);
                    continue;
                }
                if key == VK_RETURN.0 {
                    // Enter in a key field saves that row.
                    let focus = GetFocus();
                    let row = with_ui(|ui| ui.edits.iter().position(|e| *e == focus)).flatten();
                    if let Some(row) = row {
                        save(hwnd, row);
                        continue;
                    }
                }
            }
            if ours && IsDialogMessageW(hwnd, &msg).as_bool() {
                if msg.message == WM_KEYDOWN && msg.wParam.0 as u16 == VK_TAB.0 {
                    ensure_visible(hwnd, GetFocus());
                }
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    cleanup();
}

/// After the window is destroyed: free fonts, brushes and the callback.
fn cleanup() {
    UI.with(|c| c.borrow_mut().take());
    ROWS.with(|c| c.borrow_mut().clear());
    ON_SAVED.with(|c| c.borrow_mut().take());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_fits_every_vendor() {
        for dpi in [96, 120, 144, 192] {
            let l = layout(dpi, KEY_VENDORS.len(), scale(18, dpi));
            assert_eq!(l.cards.len(), KEY_VENDORS.len());
            for c in &l.cards {
                assert!(c.field.right < c.save.left);
                assert!(c.save.right < c.remove.left);
                assert!(c.remove.right < c.test.left);
                assert!(c.test.right <= c.card.right);
                assert!(c.edit.left > c.field.left && c.edit.right < c.field.right);
                assert!(c.edit.top >= c.field.top && c.edit.bottom <= c.field.bottom);
                assert!(c.field.bottom < c.card.bottom);
            }
            assert!(l.footer.top > l.cards.last().unwrap().card.bottom);
            assert!(l.content_h > l.footer.bottom);
        }
    }
}
