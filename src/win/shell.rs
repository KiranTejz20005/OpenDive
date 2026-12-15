//! `open "App Name"`: bring a running app forward, open a known folder, or
//! launch the app; Start search is the last resort.

use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Music, FOLDERID_Pictures,
    FOLDERID_Videos, KF_FLAG_DEFAULT, SHGetKnownFolderPath, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, SW_RESTORE, SW_SHOWNORMAL,
    SetForegroundWindow, ShowWindow,
};
use windows::core::{BOOL, PCWSTR};

use super::{from_wide, wide};

/// The executable name (no extension) of a window's process.
pub fn process_name(hwnd: HWND) -> Option<String> {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        return None;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 1024];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            h,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut n,
        )
        .is_ok();
        let _ = windows::Win32::Foundation::CloseHandle(h);
        if !ok {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..n as usize]);
        std::path::Path::new(&path)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
    }
}

pub fn window_title(hwnd: HWND) -> String {
    unsafe {
        let n = GetWindowTextLengthW(hwnd);
        if n <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; n as usize + 1];
        GetWindowTextW(hwnd, &mut buf);
        from_wide(&buf)
    }
}

/// "Notepad" or "Untitled - Notepad" for the front window.
pub fn front_app() -> Option<String> {
    let h = unsafe { GetForegroundWindow() };
    if h.is_invalid() {
        return None;
    }
    let title = window_title(h);
    match process_name(h) {
        Some(p) if !title.is_empty() => Some(format!("{p} ({title})")),
        Some(p) => Some(p),
        None => (!title.is_empty()).then_some(title),
    }
}

/// Common names -> what ShellExecute understands.
fn alias(name: &str) -> &str {
    match name.to_lowercase().trim_end_matches(".exe") {
        "notepad" => "notepad.exe",
        "calculator" | "calc" => "calc.exe",
        "paint" | "mspaint" => "mspaint.exe",
        "file explorer" | "explorer" | "files" | "finder" => "explorer.exe",
        "settings" | "system settings" | "system preferences" => "ms-settings:",
        "edge" | "microsoft edge" => "msedge",
        "chrome" | "google chrome" => "chrome",
        "firefox" | "mozilla firefox" => "firefox",
        "word" | "microsoft word" => "winword",
        "excel" | "microsoft excel" => "excel",
        "powerpoint" | "microsoft powerpoint" => "powerpnt",
        "outlook" | "microsoft outlook" => "outlook",
        "terminal" | "windows terminal" => "wt",
        "task manager" => "taskmgr",
        "snipping tool" => "snippingtool",
        "store" | "microsoft store" => "ms-windows-store:",
        "mail" => "outlookmail:",
        "camera" => "microsoft.windows.camera:",
        "clock" | "alarms" => "ms-clock:",
        "photos" => "ms-photos:",
        _ => name,
    }
}

fn known_folder(name: &str) -> Option<String> {
    let id = match name.to_lowercase().as_str() {
        "documents" | "my documents" => &FOLDERID_Documents,
        "downloads" => &FOLDERID_Downloads,
        "desktop" => &FOLDERID_Desktop,
        "pictures" | "photos folder" => &FOLDERID_Pictures,
        "music" => &FOLDERID_Music,
        "videos" => &FOLDERID_Videos,
        _ => return None,
    };
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

struct Find {
    needle: String,
    found: Option<HWND>,
}

unsafe extern "system" fn each(hwnd: HWND, data: LPARAM) -> BOOL {
    let f = unsafe { &mut *(data.0 as *mut Find) };
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() || unsafe { GetWindowTextLengthW(hwnd) } == 0 {
        return BOOL(1);
    }
    let title = window_title(hwnd).to_lowercase();
    let proc_ = process_name(hwnd).unwrap_or_default().to_lowercase();
    let n = &f.needle;
    if proc_ == *n
        || proc_ == n.trim_end_matches(".exe")
        || title.ends_with(&format!("- {n}"))
        || title == *n
    {
        f.found = Some(hwnd);
        return BOOL(0);
    }
    BOOL(1)
}

/// Bring an open window of this app to the front.
fn activate(name: &str) -> bool {
    let target = alias(name).trim_end_matches(".exe").to_lowercase();
    let mut f = Find {
        needle: target,
        found: None,
    };
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut f as *mut _ as isize));
        if f.found.is_none() && name.to_lowercase() != f.needle {
            f.needle = name.to_lowercase();
            let _ = EnumWindows(Some(each), LPARAM(&mut f as *mut _ as isize));
        }
        match f.found {
            Some(h) => {
                if IsIconic(h).as_bool() {
                    let _ = ShowWindow(h, SW_RESTORE);
                }
                SetForegroundWindow(h).as_bool()
            }
            None => false,
        }
    }
}

fn execute(file: &str) -> bool {
    let op = wide("open");
    let f = wide(file);
    let r = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(op.as_ptr()),
            PCWSTR(f.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    r.0 as isize > 32
}

/// How `open` got there; `NeedsSearch` means the caller should try Start search.
#[derive(Debug, PartialEq)]
pub enum Opened {
    Activated,
    Launched,
    NeedsSearch,
}

pub fn open(name: &str) -> Opened {
    let name = name.trim();
    if let Some(path) = known_folder(name) {
        return if execute(&path) {
            Opened::Launched
        } else {
            Opened::NeedsSearch
        };
    }
    if std::path::Path::new(name).exists() {
        return if execute(name) {
            Opened::Launched
        } else {
            Opened::NeedsSearch
        };
    }
    if activate(name) {
        return Opened::Activated;
    }
    if execute(alias(name)) {
        Opened::Launched
    } else {
        Opened::NeedsSearch
    }
}

pub fn open_path(path: &str) -> bool {
    execute(path)
}
