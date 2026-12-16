//! The front window and app name, and opening apps, files and links.
//!
//! `open "App Name"`: bring a running app's window forward (EWMH
//! `_NET_ACTIVE_WINDOW`), open a known folder or an existing path, or launch
//! the app from its `.desktop` entry in the XDG data dirs. An http, https or
//! mailto link opens with `xdg-open`. Every other scheme is refused, and so
//! is a link that carries credentials in the host (the same rules as on
//! Windows).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, EventMask, InputFocus,
    StackMode, Window,
};

use super::capture::{Xconn, xconn};

// ---------------------------------------------------------------- windows

fn prop(
    x: &Xconn,
    win: Window,
    name: &str,
    len: u32,
) -> Option<x11rb::protocol::xproto::GetPropertyReply> {
    let atom = x.atom(name)?;
    let r = x
        .conn
        .get_property(false, win, atom, AtomEnum::ANY, 0, len)
        .ok()?
        .reply()
        .ok()?;
    (r.format != 0).then_some(r)
}

fn prop32(x: &Xconn, win: Window, name: &str) -> Vec<u32> {
    prop(x, win, name, 4096)
        .and_then(|r| r.value32().map(|v| v.collect()))
        .unwrap_or_default()
}

fn prop_string(x: &Xconn, win: Window, name: &str) -> Option<String> {
    let r = prop(x, win, name, 1024)?;
    (r.format == 8 && !r.value.is_empty()).then(|| {
        String::from_utf8_lossy(&r.value)
            .trim_end_matches('\0')
            .to_string()
    })
}

/// The window the window manager reports as active; without one, the
/// top-level window that has the keyboard focus.
pub fn active_window() -> Option<Window> {
    let x = xconn().ok()?;
    if let Some(&w) = prop32(&x, x.root, "_NET_ACTIVE_WINDOW").first()
        && w != 0
    {
        return Some(w);
    }
    let focus = x.conn.get_input_focus().ok()?.reply().ok()?.focus;
    // 0 is None, 1 is PointerRoot.
    if focus <= 1 || focus == x.root {
        return None;
    }
    toplevel(&x, focus)
}

/// The ancestor of `win` that is a child of the root (or has WM_CLASS).
fn toplevel(x: &Xconn, mut win: Window) -> Option<Window> {
    for _ in 0..32 {
        if prop(x, win, "WM_CLASS", 256).is_some() {
            return Some(win);
        }
        let t = x.conn.query_tree(win).ok()?.reply().ok()?;
        if t.parent == x.root || t.parent == 0 {
            return Some(win);
        }
        win = t.parent;
    }
    Some(win)
}

pub fn window_title(win: Window) -> String {
    let Ok(x) = xconn() else {
        return String::new();
    };
    prop_string(&x, win, "_NET_WM_NAME")
        .or_else(|| prop_string(&x, win, "WM_NAME"))
        .unwrap_or_default()
}

/// WM_CLASS: (instance, class), e.g. ("navigator", "firefox").
pub fn wm_class(win: Window) -> Option<(String, String)> {
    let x = xconn().ok()?;
    let r = prop(&x, win, "WM_CLASS", 256)?;
    parse_wm_class(&r.value)
}

fn parse_wm_class(v: &[u8]) -> Option<(String, String)> {
    let mut parts = v
        .split(|b| *b == 0)
        .map(|p| String::from_utf8_lossy(p).to_string());
    let inst = parts.next().unwrap_or_default();
    let class = parts.next().unwrap_or_default();
    (!inst.is_empty() || !class.is_empty()).then_some((inst, class))
}

pub fn window_pid(win: Window) -> Option<u32> {
    let x = xconn().ok()?;
    prop32(&x, win, "_NET_WM_PID")
        .first()
        .copied()
        .filter(|p| *p != 0)
}

/// The process name of a window (/proc/<pid>/comm), else its WM_CLASS class.
pub fn process_name(win: Window) -> Option<String> {
    window_pid(win)
        .and_then(|p| std::fs::read_to_string(format!("/proc/{p}/comm")).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| wm_class(win).map(|(i, c)| if c.is_empty() { i } else { c }))
}

/// "gedit" or "gedit (notes.txt - gedit)" for the front window.
pub fn front_app() -> Option<String> {
    let w = active_window()?;
    let title = window_title(w);
    match process_name(w) {
        Some(p) if !title.is_empty() => Some(format!("{p} ({title})")),
        Some(p) => Some(p),
        None => (!title.is_empty()).then_some(title),
    }
}

/// A window's rectangle on the root (its client area, without decorations).
pub fn window_rect(win: Window) -> Option<[i32; 4]> {
    let x = xconn().ok()?;
    let g = x.conn.get_geometry(win).ok()?.reply().ok()?;
    let t = x
        .conn
        .translate_coordinates(win, x.root, 0, 0)
        .ok()?
        .reply()
        .ok()?;
    let r = [
        t.dst_x as i32,
        t.dst_y as i32,
        g.width as i32,
        g.height as i32,
    ];
    (r[2] > 0 && r[3] > 0).then_some(r)
}

/// Whether the window still exists.
pub fn window_exists(win: Window) -> bool {
    xconn()
        .ok()
        .and_then(|x| x.conn.get_window_attributes(win).ok()?.reply().ok())
        .is_some()
}

/// Managed top-level windows, topmost first.
fn client_windows(x: &Xconn) -> Vec<Window> {
    let mut list = prop32(x, x.root, "_NET_CLIENT_LIST_STACKING");
    if list.is_empty() {
        list = prop32(x, x.root, "_NET_CLIENT_LIST");
    }
    if list.is_empty() {
        // No EWMH window manager: the root's mapped children.
        list = x
            .conn
            .query_tree(x.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|t| t.children)
            .unwrap_or_default();
    }
    list.reverse();
    list
}

/// Whether a window matches one of the lower-case names.
fn window_matches(win: Window, needles: &[String]) -> bool {
    let class = wm_class(win);
    let title = window_title(win).to_lowercase();
    if class.is_none() && title.is_empty() {
        return false;
    }
    let proc_ = window_pid(win)
        .and_then(|p| std::fs::read_to_string(format!("/proc/{p}/comm")).ok())
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_default();
    needles.iter().any(|n| {
        let n = n.as_str();
        class
            .as_ref()
            .is_some_and(|(i, c)| i.to_lowercase() == n || c.to_lowercase() == n)
            || (!proc_.is_empty() && proc_ == n)
            || (!title.is_empty()
                && (title == n
                    || title.ends_with(&format!("- {n}"))
                    || title.ends_with(&format!("— {n}"))))
    })
}

/// Ask the window manager to bring `win` forward (and onto the screen).
pub fn activate_window(win: Window) -> bool {
    let Ok(x) = xconn() else {
        return false;
    };
    let has_wm = prop32(&x, x.root, "_NET_SUPPORTING_WM_CHECK")
        .first()
        .is_some_and(|w| *w != 0);
    if has_wm && let Some(atom) = x.atom("_NET_ACTIVE_WINDOW") {
        // Source 2: a pager/tool acting for the person, which WMs honour.
        let ev = ClientMessageEvent::new(32, win, atom, [2u32, 0, 0, 0, 0]);
        let ok = x
            .conn
            .send_event(
                false,
                x.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                ev,
            )
            .is_ok();
        let _ = x.conn.flush();
        return ok;
    }
    // No window manager: map, raise and focus it ourselves.
    let _ = x.conn.map_window(win);
    let _ = x
        .conn
        .configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
    let _ = x.conn.set_input_focus(InputFocus::PARENT, win, 0u32);
    let _ = x.conn.flush();
    x.sync();
    true
}

/// Bring an open window of one of these apps forward.
fn activate(needles: &[String]) -> bool {
    let Ok(x) = xconn() else {
        return false;
    };
    match client_windows(&x)
        .into_iter()
        .find(|w| window_matches(*w, needles))
    {
        Some(w) => activate_window(w),
        None => false,
    }
}

// ---------------------------------------------------------------- links

/// How `open` got there. `NeedsSearch`: nothing found to open (Linux has no
/// universal launcher search to fall back on).
#[derive(Debug, PartialEq)]
pub enum Opened {
    Activated,
    Launched,
    NeedsSearch,
    /// A link the safety rules don't open (file:, javascript:, credentials...).
    Refused,
}

/// What `open` should do with a name that might be a link.
#[derive(Debug, PartialEq)]
enum UrlTarget {
    /// http, https or mailto, with no credentials in the host.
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
    // C:, C:\Windows and C:/Windows are drive paths, not the scheme "c".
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
    if (scheme_l == "http" || scheme_l == "https")
        && after.starts_with("//")
        && !authority_has_credentials(after)
    {
        return UrlTarget::Launch;
    }
    UrlTarget::Refuse
}

// ---------------------------------------------------------------- processes

/// An executable on PATH.
fn which(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    if name.contains('/') {
        let p = PathBuf::from(name);
        return p
            .metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .then_some(p);
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| {
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// Start a program detached: its own process group, no terminal I/O, reaped
/// by a thread so it never lingers as a zombie.
fn spawn(args: &[String]) -> bool {
    use std::os::unix::process::CommandExt;
    let Some((prog, rest)) = args.split_first() else {
        return false;
    };
    let mut cmd = Command::new(prog);
    cmd.args(rest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    if let Some(home) = std::env::var_os("HOME") {
        cmd.current_dir(home);
    }
    match cmd.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(_) => false,
    }
}

/// Open a link, file or folder with the desktop's handler.
fn xdg_open(target: &str) -> bool {
    if which("xdg-open").is_some() {
        return spawn(&["xdg-open".into(), target.into()]);
    }
    which("gio").is_some() && spawn(&["gio".into(), "open".into(), target.into()])
}

// ---------------------------------------------------------------- folders

/// The value of `XDG_<key>_DIR` in a user-dirs.dirs file, with $HOME expanded.
fn user_dir(text: &str, key: &str, home: &str) -> Option<String> {
    let want = format!("XDG_{key}_DIR");
    text.lines().find_map(|l| {
        let (k, v) = l.trim().split_once('=')?;
        if k.trim() != want {
            return None;
        }
        let v = v.trim().trim_matches('"');
        let v = v.replace("$HOME", home).replace("${HOME}", home);
        (!v.is_empty()).then_some(v)
    })
}

fn known_folder(name: &str) -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    let (key, default) = match name.to_lowercase().as_str() {
        "home" | "home folder" | "my home" => return Some(home),
        "documents" | "my documents" => ("DOCUMENTS", "Documents"),
        "downloads" => ("DOWNLOAD", "Downloads"),
        "desktop" => ("DESKTOP", "Desktop"),
        "pictures" | "photos folder" => ("PICTURES", "Pictures"),
        "music" => ("MUSIC", "Music"),
        "videos" => ("VIDEOS", "Videos"),
        _ => return None,
    };
    let config = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| Path::new(&home).join(".config"));
    let from_file = std::fs::read_to_string(config.join("user-dirs.dirs"))
        .ok()
        .and_then(|t| user_dir(&t, key, &home));
    Some(from_file.unwrap_or_else(|| format!("{home}/{default}")))
}

// ---------------------------------------------------------------- .desktop entries

/// The parts of a `.desktop` application entry that `open` uses.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DesktopEntry {
    /// Desktop file id: "org.gnome.Nautilus" for org.gnome.Nautilus.desktop.
    pub id: String,
    pub name: String,
    /// Name[...] in the person's language.
    pub local_name: Option<String>,
    pub generic: Option<String>,
    pub keywords: Vec<String>,
    pub exec: String,
    pub try_exec: Option<String>,
    pub wm_class: Option<String>,
    pub terminal: bool,
    pub no_display: bool,
}

/// The escapes of desktop-file string values: \s \n \t \r \\.
fn unescape_value(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut it = v.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some(o) => {
                // Keep other escapes (\" \$ ...) for the Exec quoting rules.
                out.push('\\');
                out.push(o);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Parse the `[Desktop Entry]` group of an application entry. None for
/// other types, hidden entries and entries without Exec. `lang` is the
/// person's locale ("de_DE"), for a localized name.
pub fn parse_desktop(text: &str, id: &str, lang: &str) -> Option<DesktopEntry> {
    let mut e = DesktopEntry {
        id: id.to_string(),
        ..Default::default()
    };
    let short = lang.split(['_', '.', '@']).next().unwrap_or("");
    let mut in_group = false;
    let (mut kind, mut hidden) = (String::new(), false);
    let mut local: (u8, Option<String>) = (0, None);
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            in_group = line == "[Desktop Entry]";
            continue;
        }
        if !in_group {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let (k, v) = (k.trim(), unescape_value(v.trim()));
        match k {
            "Type" => kind = v,
            "Name" => e.name = v,
            "GenericName" => e.generic = Some(v),
            "Keywords" => {
                e.keywords = v
                    .split(';')
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect()
            }
            "Exec" => e.exec = v,
            "TryExec" => e.try_exec = Some(v),
            "StartupWMClass" => e.wm_class = Some(v),
            "Terminal" => e.terminal = v == "true",
            "NoDisplay" => e.no_display = v == "true",
            "Hidden" => hidden = v == "true",
            _ => {
                if let Some(loc) = k.strip_prefix("Name[").and_then(|r| r.strip_suffix(']')) {
                    let rank = if !lang.is_empty() && loc == lang.split('.').next().unwrap_or("") {
                        2
                    } else if !short.is_empty() && loc == short {
                        1
                    } else {
                        0
                    };
                    if rank > local.0 {
                        local = (rank, Some(v));
                    }
                }
            }
        }
    }
    if kind != "Application" || hidden || e.exec.is_empty() || e.name.is_empty() {
        return None;
    }
    e.local_name = local.1;
    Some(e)
}

/// The arguments of an Exec value: quoting per the Desktop Entry spec,
/// field codes removed (%f %U ... dropped; an argument that was only a
/// field code goes away), `%%` kept as `%`.
pub fn exec_args(exec: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut started = false;
    let mut only_code = false;
    let mut chars = exec.chars().peekable();
    let mut quoted = false;
    let push = |args: &mut Vec<String>, cur: &mut String, started: &mut bool, only: &mut bool| {
        if *started && !(*only && cur.is_empty()) {
            args.push(std::mem::take(cur));
        }
        cur.clear();
        *started = false;
        *only = false;
    };
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            '\\' if quoted => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            c if c.is_whitespace() && !quoted => {
                push(&mut args, &mut cur, &mut started, &mut only_code);
            }
            '%' => {
                started = true;
                match chars.next() {
                    Some('%') => cur.push('%'),
                    Some(_) if cur.is_empty() => only_code = true,
                    _ => {}
                }
            }
            c => {
                started = true;
                only_code = false;
                cur.push(c);
            }
        }
    }
    push(&mut args, &mut cur, &mut started, &mut only_code);
    args
}

/// Directories holding `applications/`, most important first.
fn data_dirs() -> Vec<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_default();
    let mut dirs = vec![
        std::env::var("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| Path::new(&home).join(".local/share")),
    ];
    let sys = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    dirs.extend(sys.split(':').filter(|s| !s.is_empty()).map(PathBuf::from));
    for extra in [
        Path::new(&home).join(".local/share/flatpak/exports/share"),
        PathBuf::from("/var/lib/flatpak/exports/share"),
        PathBuf::from("/var/lib/snapd/desktop"),
    ] {
        if !dirs.contains(&extra) {
            dirs.push(extra);
        }
    }
    dirs
}

/// Every application entry, the first of each id winning.
fn desktop_entries() -> Vec<DesktopEntry> {
    let lang = std::env::var("LC_ALL")
        .or_else(|_| std::env::var("LC_MESSAGES"))
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_default();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for d in data_dirs() {
        let base = d.join("applications");
        let mut stack = vec![base.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            for ent in rd.flatten() {
                let p = ent.path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                if p.extension().is_none_or(|e| e != "desktop") {
                    continue;
                }
                let rel = p.strip_prefix(&base).unwrap_or(&p).with_extension("");
                let id = rel.to_string_lossy().replace('/', "-");
                if !seen.insert(id.clone()) {
                    continue;
                }
                if let Ok(text) = std::fs::read_to_string(&p)
                    && let Some(e) = parse_desktop(&text, &id, &lang)
                {
                    out.push(e);
                }
            }
        }
    }
    out
}

/// How well an entry matches a lower-case name: 0 is its name, 1 its id,
/// 2 its program, 3 its generic name or a keyword, 4 its name starting with
/// or containing the words. None: no match.
pub fn match_score(e: &DesktopEntry, needle: &str) -> Option<u8> {
    let n = needle.trim().to_lowercase();
    if n.is_empty() {
        return None;
    }
    let name = e.name.to_lowercase();
    let local = e.local_name.as_deref().map(str::to_lowercase);
    if name == n || local.as_deref() == Some(n.as_str()) {
        return Some(0);
    }
    let id = e.id.to_lowercase();
    if id == n || id.rsplit('.').next() == Some(n.as_str()) {
        return Some(1);
    }
    let prog = exec_args(&e.exec)
        .into_iter()
        .find(|a| !a.contains('='))
        .map(|a| a.rsplit('/').next().unwrap_or("").to_lowercase());
    if prog.as_deref() == Some(n.as_str()) {
        return Some(2);
    }
    if e.generic.as_deref().is_some_and(|g| g.to_lowercase() == n) || e.keywords.contains(&n) {
        return Some(3);
    }
    let words: Vec<&str> = n.split_whitespace().collect();
    let has_words = |s: &str| {
        let sw: Vec<&str> = s.split(|c: char| !c.is_alphanumeric()).collect();
        words.iter().all(|w| sw.iter().any(|x| x.starts_with(w)))
    };
    if has_words(&name) || local.as_deref().is_some_and(has_words) {
        return Some(4);
    }
    None
}

/// The best entry for a name, with its score.
fn best_entry<'a>(entries: &'a [DesktopEntry], needle: &str) -> Option<(&'a DesktopEntry, u8)> {
    entries
        .iter()
        .filter_map(|e| match_score(e, needle).map(|s| (e, s)))
        .min_by_key(|(e, s)| (*s, e.no_display, e.name.len()))
}

/// Windows names and common words -> Linux apps to try, in order.
fn aliases(name: &str) -> &'static [&'static str] {
    match name.to_lowercase().trim_end_matches(".exe") {
        "notepad" | "text editor" | "editor" => &[
            "text editor",
            "gnome-text-editor",
            "gedit",
            "kate",
            "kwrite",
            "mousepad",
            "xed",
            "pluma",
        ],
        "calculator" | "calc" => &[
            "calculator",
            "gnome-calculator",
            "kcalc",
            "galculator",
            "qalculate-gtk",
        ],
        "file explorer" | "explorer" | "files" | "finder" | "file manager" => &[
            "files", "nautilus", "dolphin", "thunar", "nemo", "caja", "pcmanfm",
        ],
        "terminal" | "windows terminal" | "cmd" | "command prompt" | "powershell" => &[
            "terminal",
            "gnome-terminal",
            "konsole",
            "xfce4-terminal",
            "x-terminal-emulator",
            "xterm",
        ],
        "settings" | "system settings" | "system preferences" | "control panel" => &[
            "settings",
            "gnome-control-center",
            "systemsettings",
            "xfce4-settings-manager",
        ],
        "chrome" | "google chrome" => &[
            "google chrome",
            "google-chrome",
            "chromium",
            "chromium-browser",
        ],
        "edge" | "microsoft edge" => &["microsoft edge", "microsoft-edge"],
        "firefox" | "mozilla firefox" => &["firefox", "firefox-esr"],
        "word" | "microsoft word" => &["libreoffice writer", "lowriter"],
        "excel" | "microsoft excel" => &["libreoffice calc", "localc"],
        "powerpoint" | "microsoft powerpoint" => &["libreoffice impress", "loimpress"],
        "task manager" => &[
            "system monitor",
            "gnome-system-monitor",
            "plasma-systemmonitor",
            "ksysguard",
        ],
        "paint" | "mspaint" => &["pinta", "kolourpaint", "gimp"],
        _ => &[],
    }
}

/// The argv that launches an entry; None when its program isn't installed.
fn entry_argv(e: &DesktopEntry) -> Option<Vec<String>> {
    if let Some(t) = &e.try_exec
        && which(t).is_none()
    {
        return None;
    }
    let args = exec_args(&e.exec);
    // "env VAR=x prog" and flatpak/snap wrappers are fine: the first word must exist.
    which(args.first()?)?;
    if !e.terminal {
        return Some(args);
    }
    let (term, flag): (&str, &str) = [
        ("x-terminal-emulator", "-e"),
        ("gnome-terminal", "--"),
        ("konsole", "-e"),
        ("xfce4-terminal", "-x"),
        ("xterm", "-e"),
    ]
    .into_iter()
    .find(|(t, _)| which(t).is_some())?;
    let mut v = vec![term.to_string(), flag.to_string()];
    v.extend(args);
    Some(v)
}

/// Lower-case names an entry's windows may carry.
fn entry_needles(e: &DesktopEntry) -> Vec<String> {
    let mut v = vec![e.name.to_lowercase(), e.id.to_lowercase()];
    if let Some(last) = e.id.rsplit('.').next() {
        v.push(last.to_lowercase());
    }
    if let Some(c) = &e.wm_class {
        v.push(c.to_lowercase());
    }
    if let Some(p) = exec_args(&e.exec).into_iter().find(|a| !a.contains('=')) {
        v.push(p.rsplit('/').next().unwrap_or("").to_lowercase());
    }
    v.retain(|s| !s.is_empty());
    v.dedup();
    v
}

pub fn open(name: &str) -> Opened {
    let name = name.trim();
    if name.is_empty() {
        return Opened::NeedsSearch;
    }
    match url_target(name) {
        UrlTarget::Launch => {
            return if xdg_open(name) {
                Opened::Launched
            } else {
                Opened::NeedsSearch
            };
        }
        UrlTarget::Refuse => return Opened::Refused,
        UrlTarget::Name => {}
    }
    if let Some(path) = known_folder(name) {
        return if xdg_open(&path) {
            Opened::Launched
        } else {
            Opened::NeedsSearch
        };
    }
    let expanded = match name.strip_prefix("~/") {
        Some(rest) => std::env::var("HOME")
            .map(|h| format!("{h}/{rest}"))
            .unwrap_or_else(|_| name.to_string()),
        None => name.to_string(),
    };
    if (expanded.starts_with('/') || expanded.starts_with("./")) && Path::new(&expanded).exists() {
        return if xdg_open(&expanded) {
            Opened::Launched
        } else {
            Opened::NeedsSearch
        };
    }

    // The name itself, then the aliases: a strong match first (name, id,
    // program, generic name), then a loose one.
    let entries = desktop_entries();
    let mut candidates: Vec<&str> = vec![name];
    candidates.extend(aliases(name).iter().copied());
    let mut chosen: Option<(&DesktopEntry, u8)> = None;
    for c in &candidates {
        if let Some((e, s)) = best_entry(&entries, c)
            && s <= 3
            && entry_argv(e).is_some()
        {
            chosen = Some((e, s));
            break;
        }
    }

    // A window of the app that is already open comes forward instead.
    let mut needles: Vec<String> = candidates.iter().map(|c| c.to_lowercase()).collect();
    if let Some((e, _)) = chosen {
        needles.extend(entry_needles(e));
    }
    if activate(&needles) {
        return Opened::Activated;
    }

    if let Some((e, _)) = chosen
        && let Some(argv) = entry_argv(e)
        && spawn(&argv)
    {
        return Opened::Launched;
    }
    // A known program on PATH (only the alias list: never an arbitrary command).
    for c in aliases(name) {
        if !c.contains(' ') && which(c).is_some() && spawn(&[c.to_string()]) {
            return Opened::Launched;
        }
    }
    for c in &candidates {
        if let Some((e, _)) = best_entry(&entries, c)
            && let Some(argv) = entry_argv(e)
            && spawn(&argv)
        {
            return Opened::Launched;
        }
    }
    Opened::NeedsSearch
}

pub fn open_path(path: &str) -> bool {
    xdg_open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_launch_and_other_schemes_do_not() {
        assert_eq!(url_target("https://example.org"), UrlTarget::Launch);
        assert_eq!(url_target("HTTP://example.org/a"), UrlTarget::Launch);
        assert_eq!(url_target("mailto:a@example.org"), UrlTarget::Launch);
        assert_eq!(url_target("Firefox"), UrlTarget::Name);
        assert_eq!(url_target("/home/me/notes.txt"), UrlTarget::Name);
        assert_eq!(url_target("~/Downloads"), UrlTarget::Name);
        for name in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,hi",
            "custom:abc",
            "https://user:secret@example.org",
            "http://user@example.org",
            "mailto://other@example.org",
            "http:example.org",
            "ms-settings:bluetooth",
            "ssh://host",
            "smb://server/share",
        ] {
            assert_eq!(url_target(name), UrlTarget::Refuse, "{name}");
        }
    }

    #[test]
    fn open_refuses_bad_links_without_launching() {
        for name in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/plain,hello",
            "https://user:secret@example.org",
            "  javascript:alert(1)  ",
        ] {
            assert_eq!(open(name), Opened::Refused, "{name}");
        }
    }

    #[test]
    fn exec_field_codes_and_quoting() {
        assert_eq!(exec_args("firefox %u"), vec!["firefox"]);
        assert_eq!(exec_args("gedit %U"), vec!["gedit"]);
        assert_eq!(
            exec_args("/usr/bin/code --unity-launch %F"),
            vec!["/usr/bin/code", "--unity-launch"]
        );
        assert_eq!(exec_args("app --file=%f"), vec!["app", "--file="]);
        assert_eq!(exec_args("app 100%%"), vec!["app", "100%"]);
        assert_eq!(
            exec_args(r#""/opt/My App/run" --name "a \"b\"" %i %c %k"#),
            vec!["/opt/My App/run", "--name", r#"a "b""#]
        );
        assert_eq!(
            exec_args("env GDK_BACKEND=x11 foo"),
            vec!["env", "GDK_BACKEND=x11", "foo"]
        );
        assert_eq!(
            exec_args("flatpak run --command=x org.App  @@u %U @@"),
            vec!["flatpak", "run", "--command=x", "org.App", "@@u", "@@"]
        );
        assert_eq!(
            exec_args(r#"sh -c "echo \$HOME""#),
            vec!["sh", "-c", "echo $HOME"]
        );
        assert!(exec_args("   ").is_empty());
    }

    #[test]
    fn desktop_entries_parse_and_match() {
        let text = "\
# comment
[Desktop Entry]
Type=Application
Name=Text Editor
Name[de]=Texteditor
Name[de_AT]=Texteditor AT
GenericName=Editor
Keywords=text;notepad;
Exec=gnome-text-editor %U
TryExec=gnome-text-editor
StartupWMClass=gnome-text-editor
Terminal=false

[Desktop Action new-window]
Name=New Window
Exec=gnome-text-editor --new-window
";
        let e = parse_desktop(text, "org.gnome.TextEditor", "de_DE.UTF-8").unwrap();
        assert_eq!(e.name, "Text Editor");
        assert_eq!(e.local_name.as_deref(), Some("Texteditor"));
        assert_eq!(e.exec, "gnome-text-editor %U");
        assert_eq!(e.try_exec.as_deref(), Some("gnome-text-editor"));
        assert_eq!(e.keywords, vec!["text", "notepad"]);
        let at = parse_desktop(text, "x", "de_AT").unwrap();
        assert_eq!(at.local_name.as_deref(), Some("Texteditor AT"));

        assert_eq!(match_score(&e, "Text Editor"), Some(0));
        assert_eq!(match_score(&e, "texteditor"), Some(0));
        assert_eq!(match_score(&e, "TextEditor"), Some(0)); // local name, case folded
        assert_eq!(match_score(&e, "org.gnome.texteditor"), Some(1));
        assert_eq!(match_score(&e, "gnome-text-editor"), Some(2));
        assert_eq!(match_score(&e, "notepad"), Some(3));
        assert_eq!(match_score(&e, "text"), Some(3));
        assert_eq!(match_score(&e, "edit"), Some(4));
        assert_eq!(match_score(&e, "firefox"), None);

        assert_eq!(
            parse_desktop("[Desktop Entry]\nType=Link\nName=x\nExec=y", "x", ""),
            None
        );
        assert_eq!(
            parse_desktop(
                "[Desktop Entry]\nType=Application\nName=x\nExec=y\nHidden=true",
                "x",
                ""
            ),
            None
        );
        let v = parse_desktop(
            "[Desktop Entry]\nType=Application\nName=A\\sB\nExec=y",
            "x",
            "",
        )
        .unwrap();
        assert_eq!(v.name, "A B");
    }

    #[test]
    fn user_dirs_and_wm_class() {
        let t =
            "# comment\nXDG_DOWNLOAD_DIR=\"$HOME/Herunterladen\"\nXDG_MUSIC_DIR=\"/data/music\"\n";
        assert_eq!(
            user_dir(t, "DOWNLOAD", "/home/me").as_deref(),
            Some("/home/me/Herunterladen")
        );
        assert_eq!(
            user_dir(t, "MUSIC", "/home/me").as_deref(),
            Some("/data/music")
        );
        assert_eq!(user_dir(t, "VIDEOS", "/home/me"), None);
        assert_eq!(
            parse_wm_class(b"navigator\0firefox\0"),
            Some(("navigator".into(), "firefox".into()))
        );
        assert_eq!(parse_wm_class(b""), None);
    }

    /// `xvfb-run -a cargo test --lib linux::shell -- --ignored`: launches an
    /// app from a `.desktop` entry and brings an open window forward.
    #[test]
    #[ignore = "needs an X server and changes XDG_DATA_HOME"]
    fn launches_entries_and_activates_windows() {
        use x11rb::protocol::xproto::{CreateWindowAux, PropMode, WindowClass};
        use x11rb::wrapper::ConnectionExt as _;

        let dir = std::env::temp_dir().join(format!("opendive-shell-{}", std::process::id()));
        let apps = dir.join("applications");
        std::fs::create_dir_all(&apps).unwrap();
        let marker = dir.join("launched");
        std::fs::write(
            apps.join("opendive-probe.desktop"),
            format!(
                "[Desktop Entry]\nType=Application\nName=OpenDive Probe\nExec=touch {} %U\n",
                marker.display()
            ),
        )
        .unwrap();
        // SAFETY: the only test that reads or writes XDG_DATA_HOME.
        unsafe { std::env::set_var("XDG_DATA_HOME", &dir) };
        assert_eq!(open("opendive probe"), Opened::Launched);
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !marker.exists() && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(marker.exists(), "the entry's Exec ran");
        assert_eq!(open("no such app 1234"), Opened::NeedsSearch);
        let _ = std::fs::remove_dir_all(&dir);

        // A window of a running app comes forward instead of a new launch.
        let (conn, screen) = x11rb::connect(None).unwrap();
        let root = conn.setup().roots[screen].root;
        let win = conn.generate_id().unwrap();
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            win,
            root,
            10,
            10,
            200,
            100,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )
        .unwrap();
        conn.change_property8(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"probe-win\0ProbeWin\0",
        )
        .unwrap();
        conn.map_window(win).unwrap();
        conn.flush().unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();
        assert_eq!(open("ProbeWin"), Opened::Activated);
        assert_eq!(active_window(), Some(win));
        assert_eq!(window_rect(win), Some([10, 10, 200, 100]));
        assert!(front_app().unwrap().contains("ProbeWin"));
    }
}
