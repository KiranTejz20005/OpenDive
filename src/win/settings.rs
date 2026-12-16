//! "OpenDive — Settings": a structured tabbed window with a pure-black
//! background, bundled Geist typography, a General configuration tab, and a
//! dedicated API Keys & Endpoints tab with live Online / Offline / Rate limit
//! status badges for every supported cloud and local provider.
//!
//! Plain Win32 and GDI: standard EDIT controls, owner-drawn buttons/tabs,
//! Geist from `paint`, per-monitor DPI, and vertical scrolling when needed.

use std::cell::RefCell;
use std::collections::HashMap;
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
    EnableWindow, GetFocus, VK_ESCAPE, VK_RETURN, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, PCWSTR};

use super::paint::{self, Obj, Weight};
use super::{creds, from_wide, wide};
use crate::config::{Config, Mode, PRESETS, data_dir};
use crate::keycheck::{self, KEY_VENDORS, KeyStatus, LOCAL_VENDORS};
use crate::theme::{Rgb, geist_covers, scale};

const CLASS: &str = "OpenDiveSettings";
const TITLE: &str = "OpenDive \u{2014} Settings";
const HEADING: &str = "Settings";
const SUBTITLE: &str = "Configure assistant behavior, API keys, and live provider health.";

/// Background key/endpoint probe finished: lParam is a `Box<TestDone>`.
const WM_TEST_DONE: u32 = WM_APP + 21;
/// Switch tab from another thread: wParam is 0 (General) or 1 (ApiKeys).
const WM_SWITCH_TAB: u32 = WM_APP + 22;

// Control IDs
const ID_TAB_GENERAL: i32 = 100;
const ID_TAB_API: i32 = 101;

const ID_MODE_BASE: i32 = 210; // 210..213
const ID_PRESET_BASE: i32 = 220; // 220..226
const ID_EDIT_PROVIDER: i32 = 230;
const ID_EDIT_STT: i32 = 231;
const ID_EDIT_DECIDER: i32 = 232;
const ID_TOGGLE_BASE: i32 = 240; // 240..243
const ID_GEN_SAVE: i32 = 250;
const ID_GEN_GO_KEYS: i32 = 251;
const ID_GEN_OPEN_CFG: i32 = 252;
const ID_GEN_OPEN_LOGS: i32 = 253;

const ID_CHECK_ALL: i32 = 900;
const ID_API_BASE: i32 = 1000;
const K_EDIT: i32 = 0;
const K_SAVE: i32 = 1;
const K_REMOVE: i32 = 2;
const K_TEST: i32 = 3;

/// The open window: 0 none, -1 being created, else its HWND.
static SETTINGS_HWND: AtomicIsize = AtomicIsize::new(0);

// Pure black structured dark theme (always dark as requested).
const BG_BLACK: Rgb = Rgb(0x00, 0x00, 0x00);
const BG_CARD: Rgb = Rgb(0x0b, 0x0b, 0x0e);
const BG_SURFACE: Rgb = Rgb(0x13, 0x13, 0x18);
const BG_INPUT: Rgb = Rgb(0x05, 0x05, 0x07);
const FG_WHITE: Rgb = Rgb(0xfa, 0xfa, 0xfa);
const FG_MUTED: Rgb = Rgb(0x8e, 0x8e, 0x98);
const BORDER_SUBTLE: Rgb = Rgb(0x22, 0x22, 0x29);
const BORDER_INPUT: Rgb = Rgb(0x32, 0x32, 0x3b);
const STATUS_ONLINE: Rgb = Rgb(0x4a, 0xde, 0x80);
const STATUS_WARN: Rgb = Rgb(0xfb, 0xbf, 0x24);
const STATUS_OFFLINE: Rgb = Rgb(0xf8, 0x71, 0x71);
const STATUS_CHECKING: Rgb = Rgb(0x60, 0xa5, 0xfa);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    General,
    ApiKeys,
}

#[derive(Debug, Clone)]
pub enum SettingsEvent {
    KeySaved(String),
    ConfigSaved,
    OpenConfig,
    OpenLogs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tone {
    Neutral,
    Good,
    Warn,
    Bad,
    Info,
}

fn tone_color(t: Tone) -> Rgb {
    match t {
        Tone::Neutral => FG_MUTED,
        Tone::Good => STATUS_ONLINE,
        Tone::Warn => STATUS_WARN,
        Tone::Bad => STATUS_OFFLINE,
        Tone::Info => STATUS_CHECKING,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowKind {
    CloudKey,
    LocalEndpoint,
}

/// One API card row (either a cloud API key or a local/custom endpoint URL).
struct ApiRow {
    kind: RowKind,
    vendor: &'static str,
    label: &'static str,
    placeholder: &'static str,
    default_url: &'static str,
    env: Option<&'static str>,
    saved: bool,
    custom_url: String,
    draft: String,
    badge: String,
    detail: String,
    tone: Tone,
    testing: bool,
}

impl ApiRow {
    fn source_label(&self) -> String {
        match self.kind {
            RowKind::CloudKey => match self.env {
                Some(e) => format!("From {e}"),
                None if self.saved => "Saved in Credential Manager".into(),
                None => "Not configured".into(),
            },
            RowKind::LocalEndpoint => {
                if self.custom_url.trim().is_empty() {
                    format!("Default ({})", self.default_url)
                } else {
                    "Custom URL saved".into()
                }
            }
        }
    }

    fn status_line(&self) -> String {
        if self.detail.is_empty() || self.detail == self.badge {
            self.badge.clone()
        } else {
            self.detail.clone()
        }
    }
}

/// Editable General-tab state (persists across tab switches / DPI rebuilds).
struct GeneralState {
    mode: Mode,
    provider: String,
    stt: String,
    decider: String,
    speak: bool,
    confirmations: bool,
    private_mode: bool,
    live_wake_word: bool,
    notice: Option<(String, Tone)>,
}

impl GeneralState {
    fn from_config(cfg: &Config) -> Self {
        Self {
            mode: cfg.mode,
            provider: cfg.provider.clone(),
            stt: cfg.stt.clone(),
            decider: cfg.decider.clone(),
            speak: cfg.speak,
            confirmations: cfg.confirmations,
            private_mode: cfg.private_mode,
            live_wake_word: cfg.live_wake_word,
            notice: None,
        }
    }
}

/// The General values Save compares against: what was loaded, or last saved.
#[derive(Clone, PartialEq)]
struct GeneralValues {
    mode: Mode,
    provider: String,
    stt: String,
    decider: String,
    speak: bool,
    confirmations: bool,
    private_mode: bool,
    live_wake_word: bool,
}

impl GeneralState {
    fn values(&self) -> GeneralValues {
        GeneralValues {
            mode: self.mode,
            provider: self.provider.trim().to_string(),
            stt: self.stt.trim().to_string(),
            decider: self.decider.trim().to_string(),
            speak: self.speak,
            confirmations: self.confirmations,
            private_mode: self.private_mode,
            live_wake_word: self.live_wake_word,
        }
    }
}

struct SettingsState {
    tab: SettingsTab,
    general: GeneralState,
    /// Save writes only the General fields changed since this, so it never
    /// undoes a change made elsewhere while the window was open (a mode
    /// picked in the tray, the planner moved onto a newly saved key).
    general_base: GeneralValues,
    rows: Vec<ApiRow>,
    auto_checked_once: bool,
}

struct ApiCardRects {
    card: RECT,
    line: RECT,
    field: RECT,
    edit: RECT,
    save: RECT,
    remove: RECT,
    test: RECT,
}

struct GeneralLayout {
    mode_card: RECT,
    mode_heading: RECT,
    mode_btns: [RECT; 4],
    mode_hint: RECT,

    model_card: RECT,
    model_heading: RECT,
    preset_btns: Vec<RECT>,
    provider_label: RECT,
    provider_field: RECT,
    provider_edit: RECT,
    stt_label: RECT,
    stt_field: RECT,
    stt_edit: RECT,
    decider_label: RECT,
    decider_field: RECT,
    decider_edit: RECT,

    pref_card: RECT,
    pref_heading: RECT,
    toggle_btns: [RECT; 4],

    save_btn: RECT,
    go_keys_btn: RECT,
    open_cfg_btn: RECT,
    open_logs_btn: RECT,
    notice_rect: RECT,
}

struct ApiLayout {
    stats_card: RECT,
    stats_text: RECT,
    check_all_btn: RECT,
    cloud_heading: RECT,
    local_heading: RECT,
    cards: Vec<ApiCardRects>,
    footer: RECT,
}

struct Layout {
    width: i32,
    content_h: i32,
    title: RECT,
    subtitle: RECT,
    tab_general: RECT,
    tab_api: RECT,
    tab_line: RECT,
    general: Option<GeneralLayout>,
    api: Option<ApiLayout>,
}

/// Fonts, brushes, geometry and live child controls at one DPI.
struct Ui {
    dpi: u32,
    title_font: Obj,
    heading_font: Obj,
    body_font: Obj,
    label_font: Obj,
    small_font: Obj,
    small_font_fallback: Obj,
    _edit_font: Obj,
    button_font: Obj,
    input_brush: Obj,
    lay: Layout,
    /// All child HWNDs created for the active tab (destroyed on tab switch/rebuild).
    children: Vec<HWND>,
    /// API row EDIT handles (empty when General tab is active).
    api_edits: Vec<HWND>,
    /// API row buttons [save, remove, test] (empty when General tab is active).
    api_buttons: Vec<[HWND; 3]>,
    /// General tab EDIT handles: [provider, stt, decider].
    gen_edits: Option<[HWND; 3]>,
    scroll: i32,
}

struct TestDone {
    row: usize,
    badge: String,
    detail: String,
    tone: Tone,
}

type OnEvent = Box<dyn Fn(SettingsEvent) + Send>;

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
    static STATE: RefCell<Option<SettingsState>> = const { RefCell::new(None) };
    static ON_EVENT: RefCell<Option<OnEvent>> = const { RefCell::new(None) };
}

fn with_ui<R>(f: impl FnOnce(&Ui) -> R) -> Option<R> {
    UI.with(|c| c.try_borrow().ok().and_then(|g| g.as_ref().map(f)))
}

fn with_ui_mut<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    UI.with(|c| c.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

fn with_state<R>(f: impl FnOnce(&mut SettingsState) -> R) -> Option<R> {
    STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

fn emit(ev: SettingsEvent) {
    ON_EVENT.with(|c| {
        if let Ok(g) = c.try_borrow()
            && let Some(f) = g.as_ref()
        {
            f(ev);
        }
    });
}

/// Open the Settings window on `tab`, or switch tab and bring it to front if open.
pub fn open_settings(tab: SettingsTab, on_event: Box<dyn Fn(SettingsEvent) + Send>) {
    loop {
        let h = SETTINGS_HWND.load(Ordering::SeqCst);
        if h == -1 {
            return;
        }
        if h != 0 {
            let hwnd = HWND(h as *mut _);
            unsafe {
                if IsWindow(Some(hwnd)).as_bool() {
                    if IsIconic(hwnd).as_bool() {
                        let _ = ShowWindowAsync(hwnd, SW_RESTORE);
                    }
                    let tab_id = match tab {
                        SettingsTab::General => 0usize,
                        SettingsTab::ApiKeys => 1usize,
                    };
                    let _ = PostMessageW(Some(hwnd), WM_SWITCH_TAB, WPARAM(tab_id), LPARAM(0));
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
        .spawn(move || run_window(tab, on_event));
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

const MODE_LABELS: [(Mode, &str, &str); 4] = [
    (
        Mode::DryRun,
        "Dry run",
        "Plans and draws on screen without clicking or typing.",
    ),
    (
        Mode::Guide,
        "Guide",
        "Points at what to click; you stay in control.",
    ),
    (
        Mode::Drive,
        "Drive",
        "Clicks, types and presses keys for you (risky steps still ask).",
    ),
    (
        Mode::Background,
        "Background",
        "Keyboard & UI Automation only; never moves your mouse.",
    ),
];

const TOGGLE_LABELS: [&str; 4] = [
    "Speak replies aloud",
    "Ask before risky steps",
    "Private mode (front window only)",
    "Require wake word in Live mode",
];

fn layout(dpi: u32, tab: SettingsTab, rows: &[ApiRow], edit_h: i32) -> Layout {
    let px = |v| scale(v, dpi);
    let width = px(680);
    let pad = px(28);
    let inner = width - 2 * pad;
    let title = rect(pad, px(22), inner, px(28));
    let subtitle = rect(pad, px(52), inner, px(20));

    let tab_y = px(82);
    let tab_h = px(34);
    let tab_w = px(136);
    let tab_general = rect(pad, tab_y, tab_w, tab_h);
    let tab_api = rect(pad + tab_w + px(8), tab_y, px(170), tab_h);
    let tab_line = rect(pad, tab_y + tab_h + px(10), inner, px(1));
    let body_y = tab_line.bottom + px(18);

    match tab {
        SettingsTab::General => {
            // Mode card
            let mut y = body_y;
            let mode_card = rect(pad, y, inner, px(114));
            let ml = mode_card.left + px(18);
            let mr = mode_card.right - px(18);
            let mode_heading = rect(ml, y + px(14), mr - ml, px(20));
            let btn_gap = px(8);
            let btn_w = (mr - ml - 3 * btn_gap) / 4;
            let by = y + px(42);
            let bh = px(34);
            let mode_btns = [
                rect(ml, by, btn_w, bh),
                rect(ml + btn_w + btn_gap, by, btn_w, bh),
                rect(ml + 2 * (btn_w + btn_gap), by, btn_w, bh),
                rect(ml + 3 * (btn_w + btn_gap), by, btn_w, bh),
            ];
            let mode_hint = rect(ml, by + bh + px(8), mr - ml, px(18));
            y = mode_card.bottom + px(14);

            // Models & Speech card
            let model_heading = rect(ml, y + px(14), mr - ml, px(20));
            let mut py = y + px(42);
            let mut preset_btns = Vec::with_capacity(PRESETS.len());
            let mut px_x = ml;
            let ph = px(26);
            for (name, _) in PRESETS {
                let short = name
                    .split(" (")
                    .next()
                    .unwrap_or(name)
                    .replace("Google ", "");
                let pw = (short.len() as i32 * px(7) + px(22)).max(px(64));
                if px_x + pw > mr {
                    px_x = ml;
                    py += ph + px(6);
                }
                preset_btns.push(rect(px_x, py, pw, ph));
                px_x += pw + px(6);
            }
            let fy = py + ph + px(14);
            let fh = px(34);
            let label_w = px(148);
            let field_w = mr - ml - label_w;
            let make_row = |ry: i32| {
                let lbl = rect(ml, ry, label_w, fh);
                let fld = rect(ml + label_w, ry, field_w, fh);
                let edt = rect(
                    fld.left + px(10),
                    ry + (fh - edit_h) / 2,
                    field_w - px(20),
                    edit_h,
                );
                (lbl, fld, edt)
            };
            let (provider_label, provider_field, provider_edit) = make_row(fy);
            let (stt_label, stt_field, stt_edit) = make_row(fy + fh + px(10));
            let (decider_label, decider_field, decider_edit) = make_row(fy + 2 * (fh + px(10)));
            let model_card = rect(pad, y, inner, (decider_field.bottom + px(16)) - y);
            y = model_card.bottom + px(14);

            // Preferences card
            let pref_card = rect(pad, y, inner, px(124));
            let pref_heading = rect(ml, y + px(14), mr - ml, px(20));
            let col_w = (mr - ml - px(12)) / 2;
            let ty1 = y + px(42);
            let ty2 = ty1 + px(36);
            let th = px(30);
            let toggle_btns = [
                rect(ml, ty1, col_w, th),
                rect(ml + col_w + px(12), ty1, col_w, th),
                rect(ml, ty2, col_w, th),
                rect(ml + col_w + px(12), ty2, col_w, th),
            ];
            y = pref_card.bottom + px(16);

            // Bottom action bar
            let ah = px(36);
            let save_btn = rect(pad, y, px(132), ah);
            let go_keys_btn = rect(save_btn.right + px(10), y, px(158), ah);
            let open_logs_btn = rect(pad + inner - px(112), y, px(112), ah);
            let open_cfg_btn = rect(open_logs_btn.left - px(8) - px(126), y, px(126), ah);
            let notice_rect = rect(pad, save_btn.bottom + px(10), inner, px(20));

            Layout {
                width,
                content_h: notice_rect.bottom + px(18),
                title,
                subtitle,
                tab_general,
                tab_api,
                tab_line,
                general: Some(GeneralLayout {
                    mode_card,
                    mode_heading,
                    mode_btns,
                    mode_hint,
                    model_card,
                    model_heading,
                    preset_btns,
                    provider_label,
                    provider_field,
                    provider_edit,
                    stt_label,
                    stt_field,
                    stt_edit,
                    decider_label,
                    decider_field,
                    decider_edit,
                    pref_card,
                    pref_heading,
                    toggle_btns,
                    save_btn,
                    go_keys_btn,
                    open_cfg_btn,
                    open_logs_btn,
                    notice_rect,
                }),
                api: None,
            }
        }
        SettingsTab::ApiKeys => {
            let mut y = body_y;
            let stats_card = rect(pad, y, inner, px(54));
            let check_all_btn = rect(
                stats_card.right - px(14) - px(134),
                y + px(10),
                px(134),
                px(34),
            );
            let stats_text = RECT {
                left: stats_card.left + px(16),
                top: y + px(10),
                right: check_all_btn.left - px(12),
                bottom: y + px(44),
            };
            y = stats_card.bottom + px(16);

            let cloud_heading = rect(pad, y, inner, px(22));
            y = cloud_heading.bottom + px(8);

            let mut local_heading = RECT::default();
            let mut local_started = false;
            let (card_h, gap) = (px(98), px(10));
            let mut cards = Vec::with_capacity(rows.len());

            for row in rows {
                if row.kind == RowKind::LocalEndpoint && !local_started {
                    local_started = true;
                    y += px(10);
                    local_heading = rect(pad, y, inner, px(22));
                    y = local_heading.bottom + px(8);
                }
                let card = rect(pad, y, inner, card_h);
                let (l, r) = (card.left + px(16), card.right - px(16));
                let line = rect(l, y + px(12), r - l, px(22));
                let (by, bh) = (y + px(46), px(34));
                let test = rect(r - px(64), by, px(64), bh);
                let remove = rect(test.left - px(8) - px(78), by, px(78), bh);
                let save = rect(remove.left - px(8) - px(72), by, px(72), bh);
                let field = RECT {
                    left: l,
                    top: by,
                    right: save.left - px(10),
                    bottom: by + bh,
                };
                let edit = rect(
                    field.left + px(10),
                    by + (bh - edit_h) / 2,
                    (field.right - field.left) - px(20),
                    edit_h,
                );
                cards.push(ApiCardRects {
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
                content_h: footer.bottom + px(22),
                title,
                subtitle,
                tab_general,
                tab_api,
                tab_line,
                general: None,
                api: Some(ApiLayout {
                    stats_card,
                    stats_text,
                    check_all_btn,
                    cloud_heading,
                    local_heading,
                    cards,
                    footer,
                }),
            }
        }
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
        RegisterClassW(&wc);
    }
    name
}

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
            PCWSTR(std::ptr::without_provenance(1)),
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

fn set_cue(edit: HWND, cue_text: &str) {
    let cue = wide(cue_text);
    unsafe {
        SendMessageW(
            edit,
            EM_SETCUEBANNER,
            Some(WPARAM(1)),
            Some(LPARAM(cue.as_ptr() as isize)),
        );
    }
}

fn create_ui(hwnd: HWND, dpi: u32) -> Ui {
    let px = |v| scale(v, dpi);
    let title_font = paint::font(px(21), Weight::Medium, true);
    let heading_font = paint::font(px(14), Weight::Medium, true);
    let body_font = paint::font(px(13), Weight::Regular, true);
    let label_font = paint::font(px(14), Weight::Medium, true);
    let small_font = paint::font(px(12), Weight::Regular, true);
    let small_font_fallback = paint::font(px(12), Weight::Regular, false);
    let edit_font = paint::font(px(13), Weight::Regular, true);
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

    let (tab, lay, rows_meta, gen_vals) = with_state(|st| {
        let lay = layout(dpi, st.tab, &st.rows, edit_h);
        let meta: Vec<(RowKind, &'static str, bool, bool, String)> = st
            .rows
            .iter()
            .map(|r| {
                (
                    r.kind,
                    r.placeholder,
                    r.env.is_some(),
                    r.testing,
                    r.draft.clone(),
                )
            })
            .collect();
        let gv = (
            st.general.provider.clone(),
            st.general.stt.clone(),
            st.general.decider.clone(),
        );
        (st.tab, lay, meta, gv)
    })
    .unwrap_or_else(|| {
        (
            SettingsTab::General,
            layout(dpi, SettingsTab::General, &[], edit_h),
            Vec::new(),
            (String::new(), String::new(), String::new()),
        )
    });

    let mut children = Vec::new();
    let owner = WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32);
    children.push(child(
        hwnd,
        "BUTTON",
        "General",
        owner,
        lay.tab_general,
        ID_TAB_GENERAL,
        button_font.0,
    ));
    children.push(child(
        hwnd,
        "BUTTON",
        "API Keys & Health",
        owner,
        lay.tab_api,
        ID_TAB_API,
        button_font.0,
    ));

    let mut api_edits = Vec::new();
    let mut api_buttons = Vec::new();
    let mut gen_edits = None;

    match tab {
        SettingsTab::General => {
            if let Some(gl) = &lay.general {
                for (i, &(_, lbl, _)) in MODE_LABELS.iter().enumerate() {
                    children.push(child(
                        hwnd,
                        "BUTTON",
                        lbl,
                        owner,
                        gl.mode_btns[i],
                        ID_MODE_BASE + i as i32,
                        button_font.0,
                    ));
                }
                for (i, &(name, _)) in PRESETS.iter().enumerate() {
                    let short = name
                        .split(" (")
                        .next()
                        .unwrap_or(name)
                        .replace("Google ", "");
                    children.push(child(
                        hwnd,
                        "BUTTON",
                        &short,
                        owner,
                        gl.preset_btns[i],
                        ID_PRESET_BASE + i as i32,
                        small_font.0,
                    ));
                }
                let make_edit = |r: RECT, id: i32, val: &str, cue: &str| {
                    let e = child(
                        hwnd,
                        "EDIT",
                        val,
                        WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                        r,
                        id,
                        edit_font.0,
                    );
                    unsafe {
                        SendMessageW(e, EM_SETLIMITTEXT, Some(WPARAM(256)), Some(LPARAM(0)));
                    }
                    set_cue(e, cue);
                    e
                };
                let e_prov = make_edit(
                    gl.provider_edit,
                    ID_EDIT_PROVIDER,
                    &gen_vals.0,
                    "vendor:model (e.g. openrouter:google/gemini-3.1-flash-lite)",
                );
                let e_stt = make_edit(
                    gl.stt_edit,
                    ID_EDIT_STT,
                    &gen_vals.1,
                    "vendor:model (e.g. gemini:gemini-3.1-flash-lite)",
                );
                let e_dec = make_edit(
                    gl.decider_edit,
                    ID_EDIT_DECIDER,
                    &gen_vals.2,
                    "local or vendor:model",
                );
                children.extend([e_prov, e_stt, e_dec]);
                gen_edits = Some([e_prov, e_stt, e_dec]);

                for (i, &lbl) in TOGGLE_LABELS.iter().enumerate() {
                    children.push(child(
                        hwnd,
                        "BUTTON",
                        lbl,
                        owner,
                        gl.toggle_btns[i],
                        ID_TOGGLE_BASE + i as i32,
                        body_font.0,
                    ));
                }
                for (r, id, lbl) in [
                    (gl.save_btn, ID_GEN_SAVE, "Save Settings"),
                    (gl.go_keys_btn, ID_GEN_GO_KEYS, "Configure API Keys"),
                    (gl.open_cfg_btn, ID_GEN_OPEN_CFG, "Open config.json"),
                    (gl.open_logs_btn, ID_GEN_OPEN_LOGS, "Open run logs"),
                ] {
                    children.push(child(hwnd, "BUTTON", lbl, owner, r, id, button_font.0));
                }
            }
        }
        SettingsTab::ApiKeys => {
            if let Some(al) = &lay.api {
                let ca = child(
                    hwnd,
                    "BUTTON",
                    "Check All APIs",
                    owner,
                    al.check_all_btn,
                    ID_CHECK_ALL,
                    button_font.0,
                );
                children.push(ca);

                for (i, (card, (kind, placeholder, env, testing, draft))) in
                    al.cards.iter().zip(rows_meta.iter()).enumerate()
                {
                    let id = ID_API_BASE + 10 * i as i32;
                    let is_cloud = *kind == RowKind::CloudKey;
                    let mut es = WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32);
                    if is_cloud {
                        es |= WINDOW_STYLE(ES_PASSWORD as u32);
                    }
                    if *env {
                        es |= WS_DISABLED;
                    } else {
                        es |= WS_VISIBLE;
                    }
                    let edit = child(hwnd, "EDIT", draft, es, card.edit, id + K_EDIT, edit_font.0);
                    unsafe {
                        SendMessageW(edit, EM_SETLIMITTEXT, Some(WPARAM(4000)), Some(LPARAM(0)));
                        if is_cloud {
                            SendMessageW(
                                edit,
                                EM_SETPASSWORDCHAR,
                                Some(WPARAM(0x2022)),
                                Some(LPARAM(0)),
                            );
                        }
                    }
                    set_cue(edit, placeholder);

                    let off = if *env { WS_DISABLED } else { WINDOW_STYLE(0) };
                    let save_lbl = if is_cloud { "Save" } else { "Save URL" };
                    let rem_lbl = if is_cloud { "Remove" } else { "Reset" };
                    let save = child(
                        hwnd,
                        "BUTTON",
                        save_lbl,
                        owner | off,
                        card.save,
                        id + K_SAVE,
                        button_font.0,
                    );
                    let remove = child(
                        hwnd,
                        "BUTTON",
                        rem_lbl,
                        owner | off,
                        card.remove,
                        id + K_REMOVE,
                        button_font.0,
                    );
                    let busy = if *testing {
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
                    children.extend([edit, save, remove, test]);
                    api_edits.push(edit);
                    api_buttons.push([save, remove, test]);
                }
            }
        }
    }

    Ui {
        dpi,
        title_font,
        heading_font,
        body_font,
        label_font,
        small_font,
        small_font_fallback,
        _edit_font: edit_font,
        button_font,
        input_brush: paint::brush(BG_INPUT),
        lay,
        children,
        api_edits,
        api_buttons,
        gen_edits,
        scroll: 0,
    }
}

fn apply_theme(hwnd: HWND) {
    unsafe {
        let on = BOOL::from(true);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            std::ptr::from_ref(&on).cast(),
            size_of::<BOOL>() as u32,
        );
        for (attr, c) in [
            (DWMWA_CAPTION_COLOR, BG_BLACK),
            (DWMWA_BORDER_COLOR, BORDER_SUBTLE),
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
    Center(POINT),
    At(RECT),
}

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
    let client_h = content_h.min(work_h - frame_h - px(24)).max(px(260));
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

fn update_scrollbar(hwnd: HWND) {
    let Some((content_h, pos)) = with_ui(|ui| (ui.lay.content_h, ui.scroll)) else {
        return;
    };
    let page = client_height(hwnd).max(0);
    let si = SCROLLINFO {
        cbSize: size_of::<SCROLLINFO>() as u32,
        fMask: SIF_RANGE | SIF_PAGE | SIF_POS,
        nMin: 0,
        nMax: (content_h - 1).max(0),
        nPage: page as u32,
        nPos: pos,
        nTrackPos: 0,
    };
    unsafe {
        SetScrollInfo(hwnd, SB_VERT, &si, true);
    }
    scroll_to(hwnd, pos);
}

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
            scroll_by(hwnd, pts[0].y - px(16) - px(46));
        } else if pts[1].y > h - px(16) {
            scroll_by(hwnd, pts[1].y - h + px(28));
        }
    }
}

fn snapshot_edits() {
    let Some((gen_e, api_e)) = with_ui(|ui| (ui.gen_edits, ui.api_edits.clone())) else {
        return;
    };
    if let Some([p, s, d]) = gen_e {
        let pv = read_edit(p);
        let sv = read_edit(s);
        let dv = read_edit(d);
        with_state(|st| {
            st.general.provider = pv;
            st.general.stt = sv;
            st.general.decider = dv;
        });
    }
    if !api_e.is_empty() {
        let drafts: Vec<String> = api_e.iter().map(|e| read_edit(*e)).collect();
        with_state(|st| {
            for (row, draft) in st.rows.iter_mut().zip(drafts) {
                row.draft = draft;
            }
        });
    }
}

fn rebuild(hwnd: HWND, dpi: u32, place: Option<Place>) {
    snapshot_edits();
    let Some(children) = with_ui(|ui| ui.children.clone()) else {
        return;
    };
    let old = UI.with(|c| c.borrow_mut().take());
    unsafe {
        for c in children {
            let _ = DestroyWindow(c);
        }
    }
    drop(old);
    let ui = create_ui(hwnd, dpi);
    UI.with(|c| *c.borrow_mut() = Some(ui));
    apply_theme(hwnd);
    match place {
        Some(p) => fit_window(hwnd, p),
        None => update_scrollbar(hwnd),
    }
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

fn switch_tab(hwnd: HWND, tab: SettingsTab) {
    let changed = with_state(|st| {
        if st.tab == tab {
            false
        } else {
            st.tab = tab;
            true
        }
    })
    .unwrap_or(false);
    if !changed {
        return;
    }
    if let Some(dpi) = with_ui(|ui| ui.dpi) {
        rebuild(hwnd, dpi, None);
    }
    if tab == SettingsTab::ApiKeys {
        let should_auto = with_state(|st| {
            if st.auto_checked_once {
                false
            } else {
                st.auto_checked_once = true;
                true
            }
        })
        .unwrap_or(false);
        if should_auto {
            check_all_apis(hwnd, false);
        }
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

fn wipe(mut s: String) {
    unsafe { s.as_bytes_mut() }.fill(0);
    std::hint::black_box(&s);
}

fn wipe_wide(mut w: Vec<u16>) {
    w.fill(0);
    std::hint::black_box(&w);
}

fn invalidate_card(hwnd: HWND, row: usize) {
    let rects = with_ui(|ui| {
        let api = ui.lay.api.as_ref()?;
        let c = shift(api.cards.get(row)?.card, ui.scroll);
        let s = shift(api.stats_card, ui.scroll);
        Some((c, s))
    })
    .flatten();
    if let Some((c, s)) = rects {
        unsafe {
            let _ = InvalidateRect(Some(hwnd), Some(&c), false);
            let _ = InvalidateRect(Some(hwnd), Some(&s), false);
        }
    }
}

fn set_row_status(
    hwnd: HWND,
    row: usize,
    badge: impl Into<String>,
    detail: impl Into<String>,
    tone: Tone,
) {
    let badge = badge.into();
    let detail = detail.into();
    with_state(|st| {
        if let Some(r) = st.rows.get_mut(row) {
            r.badge = badge;
            r.detail = detail;
            r.tone = tone;
        }
    });
    invalidate_card(hwnd, row);
}

fn save_row(hwnd: HWND, row: usize) {
    let Some((kind, vendor, env, default_url)) = with_state(|st| {
        st.rows
            .get(row)
            .map(|r| (r.kind, r.vendor, r.env, r.default_url))
    })
    .flatten() else {
        return;
    };
    let Some(edit) = with_ui(|ui| ui.api_edits.get(row).copied()).flatten() else {
        return;
    };
    if env.is_some() {
        return;
    }
    let text = read_edit(edit);
    let val = text.trim();

    match kind {
        RowKind::CloudKey => {
            if val.is_empty() {
                set_row_status(hwnd, row, "Empty", "Paste an API key first", Tone::Bad);
                wipe(text);
                return;
            }
            let r = creds::write(vendor, val);
            wipe(text);
            match r {
                Ok(()) => {
                    unsafe {
                        let _ = SetWindowTextW(edit, PCWSTR(wide("").as_ptr()));
                    }
                    with_state(|st| {
                        if let Some(r) = st.rows.get_mut(row) {
                            r.saved = true;
                            r.draft.clear();
                        }
                    });
                    set_row_status(
                        hwnd,
                        row,
                        "Saved",
                        "Saved — click Test to verify",
                        Tone::Good,
                    );
                    emit(SettingsEvent::KeySaved(vendor.to_string()));
                }
                Err(e) => set_row_status(hwnd, row, "Error", e, Tone::Bad),
            }
        }
        RowKind::LocalEndpoint => {
            let url = if val.is_empty() { default_url } else { val };
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                set_row_status(
                    hwnd,
                    row,
                    "Invalid URL",
                    "URL must start with http:// or https://",
                    Tone::Bad,
                );
                return;
            }
            let (mut cfg, _) = Config::load_checked();
            if url == default_url {
                cfg.base_urls.remove(vendor);
            } else {
                cfg.base_urls.insert(vendor.to_string(), url.to_string());
            }
            match cfg.save() {
                Ok(()) => {
                    with_state(|st| {
                        if let Some(r) = st.rows.get_mut(row) {
                            r.custom_url = if url == default_url {
                                String::new()
                            } else {
                                url.to_string()
                            };
                            r.draft = url.to_string();
                        }
                    });
                    set_row_status(
                        hwnd,
                        row,
                        "Saved",
                        "URL saved — click Test to verify",
                        Tone::Good,
                    );
                    emit(SettingsEvent::ConfigSaved);
                }
                Err(e) => set_row_status(hwnd, row, "Error", e, Tone::Bad),
            }
        }
    }
}

fn remove_row(hwnd: HWND, row: usize) {
    let Some((kind, vendor, label, env, saved, default_url)) = with_state(|st| {
        st.rows
            .get(row)
            .map(|r| (r.kind, r.vendor, r.label, r.env, r.saved, r.default_url))
    })
    .flatten() else {
        return;
    };
    if env.is_some() {
        return;
    }
    match kind {
        RowKind::CloudKey => {
            if !saved {
                set_row_status(
                    hwnd,
                    row,
                    "Not set",
                    "No saved key to remove",
                    Tone::Neutral,
                );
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
                with_state(|st| {
                    if let Some(r) = st.rows.get_mut(row) {
                        r.saved = false;
                    }
                });
                set_row_status(hwnd, row, "Not set", "Key removed", Tone::Neutral);
            } else {
                set_row_status(hwnd, row, "Error", "Couldn't remove the key", Tone::Bad);
            }
        }
        RowKind::LocalEndpoint => {
            let (mut cfg, _) = Config::load_checked();
            cfg.base_urls.remove(vendor);
            let _ = cfg.save();
            if let Some(edit) = with_ui(|ui| ui.api_edits.get(row).copied()).flatten() {
                let w = wide(default_url);
                unsafe {
                    let _ = SetWindowTextW(edit, PCWSTR(w.as_ptr()));
                }
            }
            with_state(|st| {
                if let Some(r) = st.rows.get_mut(row) {
                    r.custom_url.clear();
                    r.draft = default_url.to_string();
                }
            });
            set_row_status(
                hwnd,
                row,
                "Not checked",
                "Reset to default URL",
                Tone::Neutral,
            );
            emit(SettingsEvent::ConfigSaved);
        }
    }
}

fn status_to_badge_tone(status: &KeyStatus, label: &str, model: &str) -> (String, String, Tone) {
    let badge = status.badge().to_string();
    let detail = status.message(label, model);
    let tone = match status {
        KeyStatus::Working => Tone::Good,
        KeyStatus::RateLimited | KeyStatus::OutOfCredit | KeyStatus::BadModel => Tone::Warn,
        KeyStatus::NoKey => Tone::Neutral,
        KeyStatus::InvalidKey | KeyStatus::Network(_) | KeyStatus::Other(_) => Tone::Bad,
    };
    (badge, detail, tone)
}

fn test_row(hwnd: HWND, row: usize) {
    let Some((kind, vendor, label, default_url, custom_url)) = with_state(|st| {
        st.rows.get(row).map(|r| {
            (
                r.kind,
                r.vendor,
                r.label,
                r.default_url,
                r.custom_url.clone(),
            )
        })
    })
    .flatten() else {
        return;
    };
    let busy = with_state(|st| {
        st.rows
            .get_mut(row)
            .map(|r| std::mem::replace(&mut r.testing, true))
    })
    .flatten()
    .unwrap_or(true);
    if busy {
        return;
    }

    let typed = with_ui(|ui| ui.api_edits.get(row).copied())
        .flatten()
        .map(read_edit)
        .map(|raw| {
            let t = raw.trim().to_string();
            wipe(raw);
            t
        })
        .filter(|t| !t.is_empty());

    set_row_status(hwnd, row, "Checking…", "Checking endpoint…", Tone::Info);
    if let Some(btn) = with_ui(|ui| ui.api_buttons.get(row).map(|b| b[2])).flatten() {
        unsafe {
            let _ = EnableWindow(btn, false);
        }
    }

    let target = hwnd.0 as isize;
    let spawned = std::thread::Builder::new()
        .name("opendive-keytest".into())
        .spawn(move || {
            let (cfg, _) = Config::load_checked();
            let (badge, detail, tone) = match kind {
                RowKind::CloudKey => {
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
                    status_to_badge_tone(&status, label, &model)
                }
                RowKind::LocalEndpoint => {
                    let url = typed
                        .filter(|s| !s.is_empty())
                        .or_else(|| (!custom_url.trim().is_empty()).then_some(custom_url))
                        .unwrap_or_else(|| default_url.to_string());
                    let key = cfg.api_key(vendor).or_else(|| creds::read(vendor));
                    let status = keycheck::test_endpoint(&url, key.as_deref());
                    if let Some(k) = key {
                        wipe(k);
                    }
                    status_to_badge_tone(&status, label, "")
                }
            };
            let done = Box::new(TestDone {
                row,
                badge,
                detail,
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
                drop(unsafe { Box::from_raw(p) });
            }
        });
    if spawned.is_err() {
        with_state(|st| {
            if let Some(r) = st.rows.get_mut(row) {
                r.testing = false;
            }
        });
        set_row_status(hwnd, row, "Error", "Couldn't start the check", Tone::Bad);
        if let Some(btn) = with_ui(|ui| ui.api_buttons.get(row).map(|b| b[2])).flatten() {
            unsafe {
                let _ = EnableWindow(btn, true);
            }
        }
    }
}

fn check_all_apis(hwnd: HWND, include_unset_cloud: bool) {
    let rows_to_check: Vec<usize> = with_state(|st| {
        st.rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| match r.kind {
                RowKind::CloudKey => {
                    if include_unset_cloud || r.saved || r.env.is_some() {
                        Some(i)
                    } else {
                        None
                    }
                }
                RowKind::LocalEndpoint => Some(i),
            })
            .collect()
    })
    .unwrap_or_default();

    for i in rows_to_check {
        test_row(hwnd, i);
    }
}

fn test_done(hwnd: HWND, done: TestDone) {
    with_state(|st| {
        if let Some(r) = st.rows.get_mut(done.row) {
            r.testing = false;
        }
    });
    if let Some(b) = with_ui(|ui| ui.api_buttons.get(done.row).map(|b| b[2])).flatten() {
        unsafe {
            let _ = EnableWindow(b, true);
        }
    }
    set_row_status(hwnd, done.row, done.badge, done.detail, done.tone);
}

fn save_general(hwnd: HWND) {
    snapshot_edits();
    let Some((now, base)) = with_state(|st| (st.general.values(), st.general_base.clone())) else {
        return;
    };

    // Only what changed here: the file may have moved on since it was loaded.
    let (mut cfg, _) = Config::load_checked();
    if now.mode != base.mode {
        cfg.mode = now.mode;
    }
    if now.provider != base.provider && !now.provider.is_empty() {
        cfg.provider = now.provider.clone();
    }
    if now.stt != base.stt && !now.stt.is_empty() {
        cfg.stt = now.stt.clone();
    }
    if now.decider != base.decider && !now.decider.is_empty() {
        cfg.decider = now.decider.clone();
    }
    if now.speak != base.speak {
        cfg.speak = now.speak;
    }
    if now.confirmations != base.confirmations {
        cfg.confirmations = now.confirmations;
    }
    if now.private_mode != base.private_mode {
        cfg.private_mode = now.private_mode;
    }
    if now.live_wake_word != base.live_wake_word {
        cfg.live_wake_word = now.live_wake_word;
    }

    match cfg.save() {
        Ok(()) => {
            with_state(|st| {
                st.general_base = now;
                st.general.notice = Some(("Settings saved.".into(), Tone::Good));
            });
            emit(SettingsEvent::ConfigSaved);
        }
        Err(e) => {
            with_state(|st| {
                st.general.notice = Some((format!("Could not save: {e}"), Tone::Bad));
            });
        }
    }
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

const ONE_LINE: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_SINGLELINE.0 | DT_VCENTER.0 | DT_LEFT.0);

fn paint_general(hdc: HDC, gl: &GeneralLayout, ui: &Ui, st: &SettingsState, focus: HWND) {
    let s = ui.scroll;
    let px = |v| scale(v, ui.dpi);

    // 1. Mode card
    let mc = shift(gl.mode_card, s);
    paint::round_rect(hdc, mc, px(12), Some(BG_CARD), Some(BORDER_SUBTLE));
    {
        let _f = paint::select(hdc, ui.heading_font.0);
        paint::text(
            hdc,
            shift(gl.mode_heading, s),
            "Execution Mode",
            FG_WHITE,
            ONE_LINE,
        );
    }
    let hint = MODE_LABELS
        .iter()
        .find(|(m, _, _)| *m == st.general.mode)
        .map(|(_, _, h)| *h)
        .unwrap_or("");
    {
        let _f = paint::select(hdc, ui.small_font.0);
        paint::text(
            hdc,
            shift(gl.mode_hint, s),
            hint,
            FG_MUTED,
            ONE_LINE | DT_END_ELLIPSIS,
        );
    }

    // 2. Models & Speech card
    let mdc = shift(gl.model_card, s);
    paint::round_rect(hdc, mdc, px(12), Some(BG_CARD), Some(BORDER_SUBTLE));
    {
        let _f = paint::select(hdc, ui.heading_font.0);
        paint::text(
            hdc,
            shift(gl.model_heading, s),
            "Planner & Speech Models",
            FG_WHITE,
            ONE_LINE,
        );
    }
    let gen_edits = ui.gen_edits.unwrap_or_default();
    for (idx, (lbl_r, fld_r, text)) in [
        (gl.provider_label, gl.provider_field, "Planner (provider)"),
        (gl.stt_label, gl.stt_field, "Speech to text (stt)"),
        (gl.decider_label, gl.decider_field, "Risk decider"),
    ]
    .iter()
    .enumerate()
    {
        let _f = paint::select(hdc, ui.body_font.0);
        paint::text(hdc, shift(*lbl_r, s), text, FG_MUTED, ONE_LINE);
        let edge = if gen_edits[idx] == focus {
            FG_WHITE
        } else {
            BORDER_INPUT
        };
        paint::round_rect(hdc, shift(*fld_r, s), px(8), Some(BG_INPUT), Some(edge));
    }

    // 3. Preferences card
    let pc = shift(gl.pref_card, s);
    paint::round_rect(hdc, pc, px(12), Some(BG_CARD), Some(BORDER_SUBTLE));
    {
        let _f = paint::select(hdc, ui.heading_font.0);
        paint::text(
            hdc,
            shift(gl.pref_heading, s),
            "Behavior & Privacy",
            FG_WHITE,
            ONE_LINE,
        );
    }

    if let Some((msg, tone)) = &st.general.notice {
        let font = if geist_covers(msg) {
            &ui.small_font
        } else {
            &ui.small_font_fallback
        };
        let _f = paint::select(hdc, font.0);
        paint::text(
            hdc,
            shift(gl.notice_rect, s),
            msg,
            tone_color(*tone),
            ONE_LINE | DT_END_ELLIPSIS,
        );
    }
}

fn paint_api(hdc: HDC, client: RECT, al: &ApiLayout, ui: &Ui, st: &SettingsState, focus: HWND) {
    let s = ui.scroll;
    let px = |v| scale(v, ui.dpi);

    // Stats summary bar
    let sc = shift(al.stats_card, s);
    paint::round_rect(hdc, sc, px(12), Some(BG_CARD), Some(BORDER_SUBTLE));
    let mut online = 0usize;
    let mut rate_limited = 0usize;
    let mut offline = 0usize;
    let mut unset = 0usize;
    let mut checking = 0usize;
    for r in &st.rows {
        if r.testing {
            checking += 1;
        } else if r.badge == "Online" {
            online += 1;
        } else if r.badge == "Rate limit reached" || r.badge == "Out of credit" {
            rate_limited += 1;
        } else if r.badge == "Not set" || r.badge == "Not checked" {
            unset += 1;
        } else {
            offline += 1;
        }
    }
    let summary = if checking > 0 {
        format!(
            "{online} Online  \u{2022}  {rate_limited} Rate limited  \u{2022}  {offline} Offline  \u{2022}  {checking} Checking\u{2026}"
        )
    } else {
        format!(
            "{online} Online  \u{2022}  {rate_limited} Rate limited  \u{2022}  {offline} Offline  \u{2022}  {unset} Not set"
        )
    };
    {
        let _f = paint::select(hdc, ui.label_font.0);
        paint::text(
            hdc,
            shift(al.stats_text, s),
            &summary,
            FG_WHITE,
            ONE_LINE | DT_END_ELLIPSIS,
        );
    }

    // Section headings
    {
        let _f = paint::select(hdc, ui.heading_font.0);
        paint::text(
            hdc,
            shift(al.cloud_heading, s),
            "Cloud AI & Voice APIs (stored in Windows Credential Manager)",
            FG_WHITE,
            ONE_LINE,
        );
        paint::text(
            hdc,
            shift(al.local_heading, s),
            "Local & Custom OpenAI-Compatible Endpoints",
            FG_WHITE,
            ONE_LINE,
        );
    }

    for (i, (row, card)) in st.rows.iter().zip(al.cards.iter()).enumerate() {
        let cr = shift(card.card, s);
        if cr.bottom < client.top || cr.top > client.bottom {
            continue;
        }
        paint::round_rect(hdc, cr, px(12), Some(BG_CARD), Some(BORDER_SUBTLE));
        let line = shift(card.line, s);

        let label_w = {
            let _f = paint::select(hdc, ui.label_font.0);
            paint::text(hdc, line, row.label, FG_WHITE, ONE_LINE);
            paint::measure(hdc, row.label, 0, DT_SINGLELINE).0
        };
        let src = row.source_label();
        let src_rc = RECT {
            left: line.left + label_w + px(10),
            ..line
        };
        let src_w = {
            let _f = paint::select(hdc, ui.small_font.0);
            paint::text(hdc, src_rc, &src, FG_MUTED, ONE_LINE);
            paint::measure(hdc, &src, 0, DT_SINGLELINE).0
        };

        // Live status indicator (dot + status badge / message) on right of card header
        let status_txt = row.status_line();
        let color = tone_color(row.tone);
        let font = if geist_covers(&status_txt) {
            &ui.small_font
        } else {
            &ui.small_font_fallback
        };
        let (st_w, _) = {
            let _f = paint::select(hdc, font.0);
            paint::measure(hdc, &status_txt, 0, DT_SINGLELINE)
        };
        let max_left = src_rc.left + src_w + px(14);
        let dot_r = px(4);
        let text_left = (line.right - st_w).max(max_left + dot_r * 2 + px(8));
        let dot_x = text_left - px(8) - dot_r;
        let dot_y = (line.top + line.bottom) / 2;
        if dot_x - dot_r >= max_left {
            paint::dot(hdc, dot_x, dot_y, dot_r, color);
        }
        {
            let _f = paint::select(hdc, font.0);
            let r = RECT {
                left: text_left,
                ..line
            };
            paint::text(
                hdc,
                r,
                &status_txt,
                color,
                DT_SINGLELINE | DT_VCENTER | DT_RIGHT | DT_END_ELLIPSIS,
            );
        }

        let field = shift(card.field, s);
        match row.env {
            Some(env) => {
                paint::round_rect(hdc, field, px(8), Some(BG_SURFACE), Some(BORDER_SUBTLE));
                let _f = paint::select(hdc, ui.small_font.0);
                let r = RECT {
                    left: field.left + px(10),
                    right: field.right - px(10),
                    ..field
                };
                paint::text(
                    hdc,
                    r,
                    &format!("Controlled by {env} environment variable."),
                    FG_MUTED,
                    ONE_LINE | DT_END_ELLIPSIS,
                );
            }
            None => {
                let edge = if ui.api_edits.get(i) == Some(&focus) {
                    FG_WHITE
                } else {
                    BORDER_INPUT
                };
                paint::round_rect(hdc, field, px(8), Some(BG_INPUT), Some(edge));
            }
        }
    }

    let _f = paint::select(hdc, ui.small_font.0);
    paint::text(
        hdc,
        shift(al.footer, s),
        "Keys are stored in Windows Credential Manager. Local URLs are saved to config.json.",
        FG_MUTED,
        ONE_LINE | DT_END_ELLIPSIS,
    );
}

fn paint_content(hdc: HDC, client: RECT, ui: &Ui, focus: HWND) {
    let s = ui.scroll;
    {
        let bg = paint::brush(BG_BLACK);
        unsafe {
            FillRect(hdc, &client, HBRUSH(bg.0.0));
        }
    }
    {
        let _f = paint::select(hdc, ui.title_font.0);
        paint::text(hdc, shift(ui.lay.title, s), HEADING, FG_WHITE, ONE_LINE);
    }
    {
        let _f = paint::select(hdc, ui.body_font.0);
        paint::text(
            hdc,
            shift(ui.lay.subtitle, s),
            SUBTITLE,
            FG_MUTED,
            ONE_LINE | DT_END_ELLIPSIS,
        );
    }
    {
        let line_brush = paint::brush(BORDER_SUBTLE);
        let lr = shift(ui.lay.tab_line, s);
        unsafe {
            FillRect(hdc, &lr, HBRUSH(line_brush.0.0));
        }
    }

    STATE.with(|c| {
        let Ok(guard) = c.try_borrow() else { return };
        let Some(st) = guard.as_ref() else { return };
        match st.tab {
            SettingsTab::General => {
                if let Some(gl) = &ui.lay.general {
                    paint_general(hdc, gl, ui, st, focus);
                }
            }
            SettingsTab::ApiKeys => {
                if let Some(al) = &ui.lay.api {
                    paint_api(hdc, client, al, ui, st, focus);
                }
            }
        }
    });
}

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
            if !mem.is_invalid() {
                let _ = DeleteDC(mem);
            }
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

fn draw_button(dis: &DRAWITEMSTRUCT, ui: &Ui) {
    let hdc = dis.hDC;
    let r = dis.rcItem;
    let pressed = dis.itemState.0 & ODS_SELECTED.0 != 0;
    let focus = dis.itemState.0 & ODS_FOCUS.0 != 0;
    let disabled = dis.itemState.0 & ODS_DISABLED.0 != 0;
    let id = dis.CtlID as i32;

    let mut label = String::new();
    let mut is_primary = false;
    let mut is_active = false;
    let mut parent_bg = BG_CARD;
    let mut is_toggle = false;
    let mut toggle_on = false;

    STATE.with(|c| {
        let Ok(g) = c.try_borrow() else { return };
        let Some(st) = g.as_ref() else { return };
        match id {
            ID_TAB_GENERAL => {
                label = "General".into();
                parent_bg = BG_BLACK;
                is_active = st.tab == SettingsTab::General;
            }
            ID_TAB_API => {
                label = "API Keys & Health".into();
                parent_bg = BG_BLACK;
                is_active = st.tab == SettingsTab::ApiKeys;
            }
            ID_CHECK_ALL => {
                label = "Check All APIs".into();
                is_primary = true;
            }
            ID_GEN_SAVE => {
                label = "Save Settings".into();
                parent_bg = BG_BLACK;
                is_primary = true;
            }
            ID_GEN_GO_KEYS => {
                label = "Configure API Keys".into();
                parent_bg = BG_BLACK;
            }
            ID_GEN_OPEN_CFG => {
                label = "Open config.json".into();
                parent_bg = BG_BLACK;
            }
            ID_GEN_OPEN_LOGS => {
                label = "Open run logs".into();
                parent_bg = BG_BLACK;
            }
            x if (ID_MODE_BASE..ID_MODE_BASE + 4).contains(&x) => {
                let idx = (x - ID_MODE_BASE) as usize;
                label = MODE_LABELS[idx].1.into();
                is_active = st.general.mode == MODE_LABELS[idx].0;
            }
            x if (ID_PRESET_BASE..ID_PRESET_BASE + PRESETS.len() as i32).contains(&x) => {
                let idx = (x - ID_PRESET_BASE) as usize;
                let (name, spec) = PRESETS[idx];
                label = name
                    .split(" (")
                    .next()
                    .unwrap_or(name)
                    .replace("Google ", "");
                is_active = st.general.provider.trim() == spec;
            }
            x if (ID_TOGGLE_BASE..ID_TOGGLE_BASE + 4).contains(&x) => {
                let idx = (x - ID_TOGGLE_BASE) as usize;
                is_toggle = true;
                toggle_on = match idx {
                    0 => st.general.speak,
                    1 => st.general.confirmations,
                    2 => st.general.private_mode,
                    _ => st.general.live_wake_word,
                };
                label = TOGGLE_LABELS[idx].into();
            }
            x if x >= ID_API_BASE => {
                let row = ((x - ID_API_BASE) / 10) as usize;
                let kind = (x - ID_API_BASE) % 10;
                let is_cloud = st
                    .rows
                    .get(row)
                    .map(|r| r.kind == RowKind::CloudKey)
                    .unwrap_or(true);
                match kind {
                    K_SAVE => {
                        label = if is_cloud { "Save" } else { "Save URL" }.into();
                        is_primary = true;
                    }
                    K_REMOVE => {
                        label = if is_cloud { "Remove" } else { "Reset" }.into();
                    }
                    _ => {
                        label = "Test".into();
                    }
                }
            }
            _ => {}
        }
    });

    unsafe {
        let bg = paint::brush(parent_bg);
        FillRect(hdc, &r, HBRUSH(bg.0.0));
    }

    let radius = scale(8, ui.dpi);
    let px = |v| scale(v, ui.dpi);

    if is_toggle {
        let fill = if pressed { BG_SURFACE } else { BG_INPUT };
        let edge = if toggle_on {
            STATUS_ONLINE
        } else if focus {
            FG_WHITE
        } else {
            BORDER_SUBTLE
        };
        paint::round_rect(hdc, r, radius, Some(fill), Some(edge));
        let dot_r = px(5);
        let dot_x = r.left + px(14);
        let dot_y = (r.top + r.bottom) / 2;
        paint::dot(
            hdc,
            dot_x,
            dot_y,
            dot_r,
            if toggle_on {
                STATUS_ONLINE
            } else {
                BORDER_INPUT
            },
        );
        let tr = RECT {
            left: dot_x + dot_r + px(10),
            right: r.right - px(10),
            ..r
        };
        let _f = paint::select(hdc, ui.small_font.0);
        paint::text(
            hdc,
            tr,
            &label,
            if toggle_on { FG_WHITE } else { FG_MUTED },
            DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_END_ELLIPSIS,
        );
        return;
    }

    let (fill, edge, ink) = if disabled {
        (BG_SURFACE, Some(BORDER_SUBTLE), FG_MUTED)
    } else if is_primary || is_active {
        let fill = if pressed { FG_MUTED } else { FG_WHITE };
        (fill, None, BG_BLACK)
    } else {
        let fill = if pressed { BG_SURFACE } else { BG_CARD };
        let edge = if focus { FG_WHITE } else { BORDER_INPUT };
        (fill, Some(edge), FG_WHITE)
    };

    paint::round_rect(hdc, r, radius, Some(fill), edge);
    if (is_primary || is_active) && focus && !disabled {
        let i = px(3);
        let inner = RECT {
            left: r.left + i,
            top: r.top + i,
            right: r.right - i,
            bottom: r.bottom - i,
        };
        paint::round_rect(hdc, inner, radius - i, None, Some(BG_BLACK));
    }

    let font = if (ID_PRESET_BASE..ID_PRESET_BASE + PRESETS.len() as i32).contains(&id) {
        ui.small_font.0
    } else {
        ui.button_font.0
    };
    let _f = paint::select(hdc, font);
    paint::text(hdc, r, &label, ink, DT_SINGLELINE | DT_VCENTER | DT_CENTER);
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
            } else if id == ID_TAB_GENERAL && code == BN_CLICKED {
                switch_tab(hwnd, SettingsTab::General);
            } else if id == ID_TAB_API && code == BN_CLICKED {
                switch_tab(hwnd, SettingsTab::ApiKeys);
            } else if id == ID_CHECK_ALL && code == BN_CLICKED {
                check_all_apis(hwnd, true);
            } else if (ID_MODE_BASE..ID_MODE_BASE + 4).contains(&id) && code == BN_CLICKED {
                let m = MODE_LABELS[(id - ID_MODE_BASE) as usize].0;
                with_state(|st| st.general.mode = m);
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            } else if (ID_PRESET_BASE..ID_PRESET_BASE + PRESETS.len() as i32).contains(&id)
                && code == BN_CLICKED
            {
                let spec = PRESETS[(id - ID_PRESET_BASE) as usize].1;
                with_state(|st| st.general.provider = spec.to_string());
                if let Some(edit) = with_ui(|ui| ui.gen_edits.map(|e| e[0])).flatten() {
                    let w = wide(spec);
                    unsafe {
                        let _ = SetWindowTextW(edit, PCWSTR(w.as_ptr()));
                    }
                }
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            } else if (ID_TOGGLE_BASE..ID_TOGGLE_BASE + 4).contains(&id) && code == BN_CLICKED {
                let idx = (id - ID_TOGGLE_BASE) as usize;
                with_state(|st| match idx {
                    0 => st.general.speak = !st.general.speak,
                    1 => st.general.confirmations = !st.general.confirmations,
                    2 => st.general.private_mode = !st.general.private_mode,
                    _ => st.general.live_wake_word = !st.general.live_wake_word,
                });
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            } else if id == ID_GEN_SAVE && code == BN_CLICKED {
                save_general(hwnd);
            } else if id == ID_GEN_GO_KEYS && code == BN_CLICKED {
                switch_tab(hwnd, SettingsTab::ApiKeys);
            } else if id == ID_GEN_OPEN_CFG && code == BN_CLICKED {
                emit(SettingsEvent::OpenConfig);
            } else if id == ID_GEN_OPEN_LOGS && code == BN_CLICKED {
                emit(SettingsEvent::OpenLogs);
            } else if (ID_EDIT_PROVIDER..=ID_EDIT_DECIDER).contains(&id)
                && (code == EN_SETFOCUS || code == EN_KILLFOCUS)
            {
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            } else if id >= ID_API_BASE {
                let row = ((id - ID_API_BASE) / 10) as usize;
                match (id - ID_API_BASE) % 10 {
                    K_EDIT if code == EN_SETFOCUS || code == EN_KILLFOCUS => {
                        invalidate_card(hwnd, row);
                    }
                    K_SAVE if code == BN_CLICKED => save_row(hwnd, row),
                    K_REMOVE if code == BN_CLICKED => remove_row(hwnd, row),
                    K_TEST if code == BN_CLICKED => test_row(hwnd, row),
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_SWITCH_TAB => {
            let tab = if wp.0 == 1 {
                SettingsTab::ApiKeys
            } else {
                SettingsTab::General
            };
            switch_tab(hwnd, tab);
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
                SetTextColor(hdc, COLORREF(FG_WHITE.colorref()));
                SetBkColor(hdc, COLORREF(BG_INPUT.colorref()));
                ui.input_brush.0.0 as isize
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

fn build_rows(base_urls: &HashMap<String, String>) -> Vec<ApiRow> {
    let mut rows = Vec::with_capacity(KEY_VENDORS.len() + LOCAL_VENDORS.len());
    for &(vendor, label, _) in KEY_VENDORS {
        let env = keycheck::env_source(vendor);
        let saved = creds::read(vendor).map(wipe).is_some();
        let configured = env.is_some() || saved;
        rows.push(ApiRow {
            kind: RowKind::CloudKey,
            vendor,
            label,
            placeholder: keycheck::placeholder_for(vendor),
            default_url: "",
            env,
            saved,
            custom_url: String::new(),
            draft: String::new(),
            badge: if configured {
                "Saved".into()
            } else {
                "Not set".into()
            },
            detail: if configured {
                "Saved — click Test".into()
            } else {
                "Not set".into()
            },
            tone: Tone::Neutral,
            testing: false,
        });
    }
    for &(vendor, label, default_url) in LOCAL_VENDORS {
        let custom_url = base_urls.get(vendor).cloned().unwrap_or_default();
        let draft = if custom_url.is_empty() {
            default_url.to_string()
        } else {
            custom_url.clone()
        };
        rows.push(ApiRow {
            kind: RowKind::LocalEndpoint,
            vendor,
            label,
            placeholder: keycheck::placeholder_for(vendor),
            default_url,
            env: None,
            saved: false,
            custom_url,
            draft,
            badge: "Not checked".into(),
            detail: "Not checked".into(),
            tone: Tone::Neutral,
            testing: false,
        });
    }
    rows
}

fn run_window(tab: SettingsTab, on_event: OnEvent) {
    paint::load_fonts();
    ON_EVENT.with(|c| *c.borrow_mut() = Some(on_event));
    let (cfg, _) = Config::load_checked();
    let rows = build_rows(&cfg.base_urls);
    let general = GeneralState::from_config(&cfg);
    STATE.with(|c| {
        *c.borrow_mut() = Some(SettingsState {
            tab,
            general_base: general.values(),
            general,
            rows,
            auto_checked_once: false,
        });
    });

    let class = register_class();
    let mut cursor = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut cursor);
    }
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
            700,
            620,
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
    UI.with(|c| *c.borrow_mut() = Some(ui));
    apply_theme(hwnd);
    fit_window(hwnd, Place::Center(cursor));
    if tab == SettingsTab::ApiKeys {
        with_state(|s| s.auto_checked_once = true);
        check_all_apis(hwnd, false);
    }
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
                    let focus = GetFocus();
                    let api_row =
                        with_ui(|ui| ui.api_edits.iter().position(|e| *e == focus)).flatten();
                    if let Some(row) = api_row {
                        save_row(hwnd, row);
                        continue;
                    }
                    let in_gen = with_ui(|ui| ui.gen_edits.is_some_and(|arr| arr.contains(&focus)))
                        .unwrap_or(false);
                    if in_gen {
                        save_general(hwnd);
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
        // Checks that finished after the window closed: free their results.
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, WM_TEST_DONE, WM_TEST_DONE, PM_REMOVE).as_bool() {
            if msg.lParam.0 != 0 {
                drop(Box::from_raw(msg.lParam.0 as *mut TestDone));
            }
        }
    }
    cleanup();
}

fn cleanup() {
    UI.with(|c| c.borrow_mut().take());
    STATE.with(|c| c.borrow_mut().take());
    ON_EVENT.with(|c| c.borrow_mut().take());
    let _ = data_dir();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_fits_both_tabs_at_every_dpi() {
        let rows = build_rows(&HashMap::new());
        assert_eq!(rows.len(), KEY_VENDORS.len() + LOCAL_VENDORS.len());
        for dpi in [96, 120, 144, 192] {
            let lg = layout(dpi, SettingsTab::General, &rows, scale(18, dpi));
            let gl = lg.general.expect("general layout");
            assert!(gl.mode_card.bottom < gl.model_card.top);
            assert!(gl.model_card.bottom < gl.pref_card.top);
            assert!(gl.pref_card.bottom < gl.save_btn.top);
            assert!(lg.content_h > gl.notice_rect.bottom);

            let la = layout(dpi, SettingsTab::ApiKeys, &rows, scale(18, dpi));
            let al = la.api.expect("api layout");
            assert_eq!(al.cards.len(), rows.len());
            for c in &al.cards {
                assert!(c.field.right < c.save.left);
                assert!(c.save.right < c.remove.left);
                assert!(c.remove.right < c.test.left);
                assert!(c.test.right <= c.card.right);
                assert!(c.edit.left > c.field.left && c.edit.right < c.field.right);
                assert!(c.edit.top >= c.field.top && c.edit.bottom <= c.field.bottom);
                assert!(c.field.bottom < c.card.bottom);
            }
            assert!(al.footer.top > al.cards.last().unwrap().card.bottom);
            assert!(la.content_h > al.footer.bottom);
        }
    }
}
