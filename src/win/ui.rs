//! The visible parts: a tray icon with a menu, a click-through overlay that
//! shows where OpenDive acts (excluded from its own screenshots), a small
//! "Ask OpenDive" box, and Yes/No confirmations. Plain Win32 and GDI.

use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreatePen, CreateSolidBrush, DEFAULT_GUI_FONT, DeleteObject, Ellipse, EndPaint,
    FillRect, GetStockObject, GetTextExtentPoint32W, HGDIOBJ, InvalidateRect, LineTo, MoveToEx,
    NULL_BRUSH, PAINTSTRUCT, PS_SOLID, Polygon, Rectangle, RoundRect, SelectObject, SetBkMode,
    SetTextColor, TRANSPARENT, TextOutW,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::PCWSTR;

use super::{from_wide, wide};
use crate::config::Mode;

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
const KEY: COLORREF = COLORREF(0x00FF00FF); // magenta = transparent
const ORANGE: COLORREF = COLORREF(0x000078FF); // 0x00BBGGRR
const WHITE: COLORREF = COLORREF(0x00FFFFFF);
const DARK: COLORREF = COLORREF(0x00202020);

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

/// One line at the top of the screen; empty hides it.
pub fn overlay_status(text: &str) {
    let mut t: String = text.chars().take(140).collect();
    if text.chars().count() > 140 {
        t.push('…');
    }
    with_overlay(|o| o.status = t);
}

pub fn overlay_listening(on: bool) {
    with_overlay(|o| o.listening = on);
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

fn register(class: &str, proc_: WNDPROC) -> Vec<u16> {
    let name = wide(class);
    unsafe {
        let inst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW {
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

fn text(hdc: windows::Win32::Graphics::Gdi::HDC, x: i32, y: i32, s: &str, color: COLORREF) {
    let w: Vec<u16> = s.encode_utf16().collect();
    unsafe {
        SetTextColor(hdc, color);
        let _ = TextOutW(hdc, x, y, &w);
    }
}

fn paint(hwnd: HWND) {
    let vs = virtual_screen();
    let (ox, oy) = (vs.left, vs.top);
    let (shapes, status, listening) = match OVERLAY.lock() {
        Ok(g) => match g.as_ref() {
            Some(o) => (o.shapes.clone(), o.status.clone(), o.listening),
            None => (Vec::new(), String::new(), false),
        },
        Err(_) => return,
    };
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let key = CreateSolidBrush(KEY);
        let full = RECT {
            left: 0,
            top: 0,
            right: vs.right - vs.left,
            bottom: vs.bottom - vs.top,
        };
        FillRect(hdc, &full, key);
        let pen = CreatePen(PS_SOLID, 4, ORANGE);
        let old_pen = SelectObject(hdc, pen.into());
        let old_brush = SelectObject(hdc, GetStockObject(NULL_BRUSH));
        let font = GetStockObject(DEFAULT_GUI_FONT);
        let old_font = SelectObject(hdc, font);
        SetBkMode(hdc, TRANSPARENT);
        for s in &shapes {
            match s {
                Shape::Dot { x, y, label } => {
                    let (x, y) = (x - ox, y - oy);
                    let _ = Ellipse(hdc, x - 14, y - 14, x + 14, y + 14);
                    let _ = Ellipse(hdc, x - 3, y - 3, x + 3, y + 3);
                    if !label.is_empty() {
                        text(hdc, x + 18, y - 8, label, ORANGE);
                    }
                }
                Shape::Circle { x, y, r } => {
                    let (x, y) = (x - ox, y - oy);
                    let _ = Ellipse(hdc, x - r, y - r, x + r, y + r);
                }
                Shape::Rect { x, y, w, h, label } => {
                    let (x, y) = (x - ox, y - oy);
                    let _ = Rectangle(hdc, x - 3, y - 3, x + w + 3, y + h + 3);
                    if !label.is_empty() {
                        text(hdc, x, y - 18, label, ORANGE);
                    }
                }
                Shape::Arrow { x1, y1, x2, y2 } => {
                    let (a, b, c, d) = (x1 - ox, y1 - oy, x2 - ox, y2 - oy);
                    let _ = MoveToEx(hdc, a, b, None);
                    let _ = LineTo(hdc, c, d);
                    let ang = ((d - b) as f64).atan2((c - a) as f64);
                    let head = |da: f64| POINT {
                        x: c - (16.0 * (ang + da).cos()) as i32,
                        y: d - (16.0 * (ang + da).sin()) as i32,
                    };
                    let pts = [POINT { x: c, y: d }, head(0.45), head(-0.45)];
                    let fill = CreateSolidBrush(ORANGE);
                    let ob = SelectObject(hdc, fill.into());
                    let _ = Polygon(hdc, &pts);
                    SelectObject(hdc, ob);
                    let _ = DeleteObject(fill.into());
                }
            }
        }
        if !status.is_empty() || listening {
            let line = if listening && status.is_empty() {
                "Listening…".to_string()
            } else if listening {
                format!("● {status}")
            } else {
                status
            };
            let w: Vec<u16> = line.encode_utf16().collect();
            let mut sz = SIZE::default();
            let _ = GetTextExtentPoint32W(hdc, &w, &mut sz);
            // Top centre of the primary monitor.
            let pw = GetSystemMetrics(SM_CXSCREEN);
            let (bx, by) = (pw / 2 - sz.cx / 2 - 16 - ox, 12 - oy);
            let bg = CreateSolidBrush(DARK);
            let ob = SelectObject(hdc, bg.into());
            let np = CreatePen(PS_SOLID, 1, DARK);
            let op = SelectObject(hdc, np.into());
            let _ = RoundRect(hdc, bx, by, bx + sz.cx + 32, by + sz.cy + 14, 18, 18);
            SelectObject(hdc, op);
            SelectObject(hdc, ob);
            let _ = DeleteObject(bg.into());
            let _ = DeleteObject(np.into());
            text(hdc, bx + 16, by + 7, &line, WHITE);
        }
        SelectObject(hdc, old_font);
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        let _ = DeleteObject(pen.into());
        let _ = DeleteObject(key.into());
        let _ = EndPaint(hwnd, &ps);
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
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn create_overlay() {
    let class = register("OpenDiveOverlay", Some(overlay_proc));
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
        let _ = SetLayeredWindowAttributes(h, KEY, 255, LWA_COLORKEY);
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
    let tip = "OpenDive (Ctrl+Space to talk, Esc twice to stop)";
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

fn show_menu(hwnd: HWND) {
    let st = MENU.lock().map(|g| *g).unwrap_or(MenuState {
        mode: Mode::DryRun,
        live: false,
        speak: true,
        private: false,
    });
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let Ok(modes) = CreatePopupMenu() else { return };
        append(
            modes,
            10,
            "Dry run (show, don't act)",
            st.mode == Mode::DryRun,
        );
        append(modes, 11, "Drive (act for me)", st.mode == Mode::Drive);
        append(modes, 12, "Guide (point, I click)", st.mode == Mode::Guide);
        append(
            modes,
            13,
            "Background (keys only)",
            st.mode == Mode::Background,
        );
        append(menu, 1, "Ask OpenDive…", false);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let label = wide(&format!("Mode: {}", st.mode.name()));
        let _ = AppendMenuW(
            menu,
            MF_POPUP | MF_STRING,
            modes.0 as usize,
            PCWSTR(label.as_ptr()),
        );
        append(menu, 20, "Live mode (always listening)", st.live);
        append(menu, 21, "Speak replies", st.speak);
        append(menu, 22, "Private mode (front window only)", st.private);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        append(menu, 30, "Set API key…", false);
        append(menu, 31, "Open settings file", false);
        append(menu, 32, "Open run logs", false);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        append(menu, 40, "Stop (Esc twice)", false);
        append(menu, 41, "Quit", false);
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
        .0;
        let _ = DestroyMenu(menu);
        let cmd = match id {
            1 => Some(TrayCmd::Ask),
            10 => Some(TrayCmd::Mode(Mode::DryRun)),
            11 => Some(TrayCmd::Mode(Mode::Drive)),
            12 => Some(TrayCmd::Mode(Mode::Guide)),
            13 => Some(TrayCmd::Mode(Mode::Background)),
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
    create_overlay();
    let class = register("OpenDiveTray", Some(tray_proc));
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

unsafe extern "system" fn input_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = (wp.0 & 0xFFFF) as i32;
            if id == IDOK.0 || id == IDCANCEL.0 {
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, if id == IDOK.0 { 1 } else { 2 });
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 2);
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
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
    ex: WINDOW_EX_STYLE,
    rect: (i32, i32, i32, i32),
    id: i32,
) -> HWND {
    let c = wide(class);
    let t = wide(text);
    unsafe {
        let h = CreateWindowExW(
            ex,
            PCWSTR(c.as_ptr()),
            PCWSTR(t.as_ptr()),
            WS_CHILD | WS_VISIBLE | style,
            rect.0,
            rect.1,
            rect.2,
            rect.3,
            Some(parent),
            Some(HMENU(id as isize as *mut _)),
            None,
            None,
        )
        .unwrap_or_default();
        SendMessageW(
            h,
            WM_SETFONT,
            Some(WPARAM(GetStockObject(DEFAULT_GUI_FONT).0 as usize)),
            Some(LPARAM(1)),
        );
        h
    }
}

/// A one-line text box. Returns None when cancelled. `secret` hides typing
/// (for API keys). Runs its own message loop on the calling thread.
pub fn input_box(title: &str, prompt: &str, secret: bool) -> Option<String> {
    let class = register("OpenDiveInput", Some(input_proc));
    let t = wide(title);
    let (w, h) = (560, 150);
    unsafe {
        let x = GetSystemMetrics(SM_CXSCREEN) / 2 - w / 2;
        let y = GetSystemMetrics(SM_CYSCREEN) / 3 - h / 2;
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_DLGMODALFRAME,
            PCWSTR(class.as_ptr()),
            PCWSTR(t.as_ptr()),
            WS_POPUP | WS_CAPTION | WS_SYSMENU,
            x,
            y,
            w,
            h,
            None,
            None,
            None,
            None,
        )
        .ok()?;
        child(
            hwnd,
            "STATIC",
            prompt,
            WINDOW_STYLE(0),
            WINDOW_EX_STYLE(0),
            (14, 12, w - 40, 20),
            -1,
        );
        let mut es = WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32);
        if secret {
            es |= WINDOW_STYLE(ES_PASSWORD as u32);
        }
        let edit = child(
            hwnd,
            "EDIT",
            "",
            es,
            WS_EX_CLIENTEDGE,
            (14, 38, w - 44, 26),
            100,
        );
        child(
            hwnd,
            "BUTTON",
            "OK",
            WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
            WINDOW_EX_STYLE(0),
            (w - 210, 76, 84, 28),
            IDOK.0,
        );
        child(
            hwnd,
            "BUTTON",
            "Cancel",
            WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            WINDOW_EX_STYLE(0),
            (w - 116, 76, 84, 28),
            IDCANCEL.0,
        );
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(edit));
        let mut msg = MSG::default();
        while GetWindowLongPtrW(hwnd, GWLP_USERDATA) == 0
            && GetMessageW(&mut msg, None, 0, 0).as_bool()
        {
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

pub(crate) fn _unused(_: HGDIOBJ) {}
