//! `open "App Name"`: bring a running app forward, open a known folder, or
//! launch the app; Start search is the last resort. An http, https or mailto
//! link opens with the registered handler. Every other scheme is refused, and
//! so is a link that carries credentials in the host.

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
///
/// A refused link is reported as `Refused` and nothing is launched.
/// `NeedsSearch` would type the text into the Start menu.
#[derive(Debug, PartialEq)]
pub enum Opened {
    Activated,
    Launched,
    NeedsSearch,
    /// A link the safety rules don't open (file:, javascript:, credentials...).
    Refused,
}

/// Windows' own app links, the ones [`alias`] opens ("settings" is
/// `ms-settings:`). They start a built-in app or a Settings page, nothing else.
const APP_SCHEMES: [&str; 6] = [
    "ms-settings",
    "ms-windows-store",
    "outlookmail",
    "microsoft.windows.camera",
    "ms-clock",
    "ms-photos",
];

/// What `open` should do with a name that might be a link.
#[derive(Debug, PartialEq)]
enum UrlTarget {
    /// http, https or mailto, with no credentials in the host, or one of
    /// Windows' own app links ([`APP_SCHEMES`]).
    Launch,
    /// Any other scheme, `mailto://`, or `user@host` / `user:pass@host`.
    Refuse,
    /// An app, folder or path. Not a URL.
    Name,
}

fn url_scheme(name: &str) -> Option<&str> {
    let b = name.as_bytes();
    if b.first().is_none_or(|c| !c.is_ascii_alphabetic()) {
        return None;
    }
    let mut i = 1;
    while i < b.len() && (b[i].is_ascii_alphanumeric() || matches!(b[i], b'+' | b'.' | b'-')) {
        i += 1;
    }
    if i >= b.len() || b[i] != b':' {
        return None;
    }
    // C:, C:\Windows and C:/Windows are paths, not the scheme "c".
    if i == 1 && b.get(i + 1).is_none_or(|c| *c == b'\\' || *c == b'/') {
        return None;
    }
    Some(&name[..i])
}

fn authority_has_credentials(after_colon: &str) -> bool {
    let Some(rest) = after_colon.strip_prefix("//") else {
        return false;
    };
    let auth = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    auth.contains('@')
}

fn url_target(name: &str) -> UrlTarget {
    let Some(scheme) = url_scheme(name) else {
        return UrlTarget::Name;
    };
    let scheme_l = scheme.to_ascii_lowercase();
    let after = &name[scheme.len() + 1..];
    if scheme_l == "mailto" {
        return if after.starts_with("//") || authority_has_credentials(after) {
            UrlTarget::Refuse
        } else {
            UrlTarget::Launch
        };
    }
    if APP_SCHEMES.contains(&scheme_l.as_str()) && !after.starts_with("//") {
        return UrlTarget::Launch;
    }
    if (scheme_l == "http" || scheme_l == "https")
        && after.starts_with("//")
        && !authority_has_credentials(after)
    {
        return UrlTarget::Launch;
    }
    UrlTarget::Refuse
}

pub fn open(name: &str) -> Opened {
    let name = name.trim();
    match url_target(name) {
        UrlTarget::Launch => {
            return if execute(name) {
                Opened::Launched
            } else {
                Opened::NeedsSearch
            };
        }
        UrlTarget::Refuse => return Opened::Refused,
        UrlTarget::Name => {}
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_launch_and_other_schemes_do_not() {
        assert_eq!(url_target("https://example.org"), UrlTarget::Launch);
        assert_eq!(url_target("HTTP://example.org/a"), UrlTarget::Launch);
        assert_eq!(url_target("http://example.org:8080/a"), UrlTarget::Launch);
        assert_eq!(url_target("mailto:a@example.org"), UrlTarget::Launch);
        assert_eq!(
            url_target("mailto:a@example.org?subject=Hi&body=There"),
            UrlTarget::Launch
        );
        assert_eq!(url_target("Notepad"), UrlTarget::Name);
        assert_eq!(url_target("Downloads"), UrlTarget::Name);
        assert_eq!(url_target(r"C:\Users\Public"), UrlTarget::Name);
        assert_eq!(url_target("Notes.exe"), UrlTarget::Name);
        assert_eq!(url_target("D:"), UrlTarget::Name);
        assert_eq!(url_target("d:/"), UrlTarget::Name);
        assert_eq!(url_target("ms-settings:"), UrlTarget::Launch);
        assert_eq!(url_target("ms-settings:bluetooth"), UrlTarget::Launch);
        assert_eq!(url_target("MS-SETTINGS:display"), UrlTarget::Launch);
        assert_eq!(url_target("ms-clock:"), UrlTarget::Launch);
        for name in [
            "file:///C:/Windows/notepad.exe",
            "FILE:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,hi",
            "custom:abc",
            "https://user:secret@example.org",
            "http://user@example.org",
            "mailto://other@example.org",
            "http:example.org",
            "ms-settings://evil",
            "ms-msdt:/id",
            "search-ms:query=x",
        ] {
            assert_eq!(url_target(name), UrlTarget::Refuse, "{name}");
        }
    }

    #[test]
    fn open_does_not_launch_or_search_refused_links() {
        // Refused, not NeedsSearch: the caller must not type these into Start.
        for name in [
            "file:///C:/Windows/notepad.exe",
            "javascript:alert(1)",
            "data:text/plain,hello",
            "https://user:secret@example.org",
            "  javascript:alert(1)  ",
        ] {
            assert_eq!(open(name), Opened::Refused, "{name}");
        }
    }
}
