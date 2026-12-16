//! Instant commands: a small grammar matched before any model call.
//!
//! ```text
//! open <app, folder or link> -> open "<name>"
//!   example.com, github.com/trending -> open "https://..."
//!   http(s) and mailto stay as written
//! find | go back | go forward | reload | new tab | undo
//!   exact English or Spanish phrases -> one chord:
//!   control+f, alt+left, alt+right, control+r, control+t, control+z
//!   all but undo only when input goes to a known web browser
//! scroll up|down [N]         -> scroll X Y 0 DY   (N notches of 120 px, default 3)
//! next tab | previous tab    -> press control+tab | press control+shift+tab
//! zoom in | zoom out         -> press control+= | press control+-
//! press <key chord>          -> press <chord>
//! click | double click | right click   -> at the pointer
//! type <text>                -> type "<text>"
//! again | a little more      -> within 15 s of a scroll: the same scroll (half of it)
//! ```
//!
//! Shortcuts are matched before every other intent. Anything longer
//! ("find the cheapest flight", "go back to the inbox") goes to the model.
//! Quoted text is never a shortcut ("search 'undo'"). A bare "forward" is
//! not one either. Chords use control and alt.
//!
//! A match becomes ordinary command lines that run through the safety gate
//! and the mode exactly like model lines. No model, network or key needed.
//! file:, javascript: and data: are not turned into an open here; the parser
//! rejects those lines.

use std::sync::OnceLock;

use regex_lite::Regex;

use crate::commands::{MAX_TYPE_CHARS, quote};
use crate::keys::parse_combo;

pub const REPEAT_WINDOW_S: f64 = 15.0;
pub const NOTCH_PX: i64 = 120;
pub const DEFAULT_NOTCHES: i64 = 3;
pub const MAX_NOTCHES: i64 = 30;
pub const MAX_OPEN_CHARS: usize = 60;

#[derive(Debug, Clone, PartialEq)]
pub enum Intent {
    Open(String),
    Scroll { dy: i64 },
    Press(Vec<String>),
    Click { right: bool, count: u8 },
    Type(String),
    Repeat { dx: i64, dy: i64, scale: f64 },
}

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).expect("valid regex"))
}

fn tasky(s: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"(?i)\b(and|then|in|into|on|onto|to|with|for|from|at|about|after|before|until|so|that|which|if)\b|[,;:!?]").is_match(s)
}

fn article(s: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"(?i)^(a|an|the|my|some|this|that|new)\b").is_match(s)
}

fn quoted(s: &str) -> Option<String> {
    let c: Vec<char> = s.trim().chars().collect();
    if c.len() >= 2 {
        let (a, b) = (c[0], c[c.len() - 1]);
        if (a == b && (a == '"' || a == '\'')) || (a == '\u{201c}' && b == '\u{201d}') {
            return Some(c[1..c.len() - 1].iter().collect());
        }
    }
    None
}

fn printable(s: &str) -> bool {
    !s.chars().any(|c| c.is_control())
}

fn strip_polite(text: &str) -> String {
    static POLITE: OnceLock<Regex> = OnceLock::new();
    static PLEASE: OnceLock<Regex> = OnceLock::new();
    let s = text.trim();
    let s = re(
        &POLITE,
        r"(?i)^(?:please\s+|(?:hey\s+)?open\s?dive[,\s]+|can you\s+|could you\s+)+",
    )
    .replace(s, "")
    .to_string();
    re(&PLEASE, r"(?i),?\s+please[.!]*$")
        .replace(s.trim(), "")
        .trim()
        .to_string()
}

/// Drop a trailing sentence mark. A final `.` or `!` on a link is kept by
/// checking the link before this runs.
fn finish(request: &str) -> String {
    request
        .replace('\u{2019}', "'")
        .trim_end_matches([' ', '.', '!'])
        .trim()
        .to_string()
}

fn has_quote(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c,
            '"' | '\''
                | '\u{201c}'
                | '\u{201d}'
                | '\u{2018}'
                | '\u{2019}'
                | '\u{00ab}'
                | '\u{00bb}'
        )
    })
}

/// Scheme prefix, or None for a Windows drive path (`C:\`, `C:/`).
fn scheme_prefix(name: &str) -> Option<&str> {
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
    if i == 1 && b.get(i + 1).is_some_and(|c| *c == b'\\' || *c == b'/') {
        return None;
    }
    Some(&name[..i])
}

fn bare_domain(name: &str) -> bool {
    let host = name.split(['/', '#', '?']).next().unwrap_or(name);
    let (domain, port) = host.split_once(':').unwrap_or((host, ""));
    if !port.is_empty() && !port.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let domain_l = domain.to_ascii_lowercase();
    let dots = domain_l.matches('.').count();
    let bundled = dots >= 2
        && (domain_l.starts_with("com.")
            || domain_l.starts_with("org.")
            || domain_l.starts_with("net.")
            || domain_l.starts_with("io."));
    let local = bundled
        || [".app", ".exe", ".txt", ".md", ".pdf", ".docx", ".xlsx"]
            .iter()
            .any(|ext| domain_l.ends_with(ext));
    if local {
        return false;
    }
    static DOMAIN: OnceLock<Regex> = OnceLock::new();
    re(
        &DOMAIN,
        r"(?i)^(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63}$",
    )
    .is_match(&domain_l)
}

/// http(s), mailto, or a bare domain written as https. Other schemes are left
/// for the parser, which rejects them.
fn instant_link(name: &str) -> Option<String> {
    if bare_domain(name) {
        return Some(format!("https://{name}"));
    }
    let scheme = scheme_prefix(name)?.to_ascii_lowercase();
    if matches!(scheme.as_str(), "http" | "https" | "mailto") {
        Some(name.to_string())
    } else {
        None
    }
}

fn open_explicit_link(request: &str) -> Option<String> {
    static OPEN: OnceLock<Regex> = OnceLock::new();
    let caps = re(&OPEN, r"(?i)^open\s+(.+)$").captures(request)?;
    let rest = caps.get(1)?.as_str();
    let target = if let Some(q) = quoted(rest) {
        q
    } else if rest.chars().any(char::is_whitespace) {
        return None;
    } else {
        rest.to_string()
    };
    instant_link(&target)
}

fn press(keys: &[&str]) -> Intent {
    Intent::Press(keys.iter().map(|s| (*s).to_string()).collect())
}

fn shortcut_regex() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        let parts = [
            r"(?P<find>find|find\s+(?:on|in)\s+(?:this\s+|the\s+)?page|(?:open|show)\s+(?:the\s+)?find(?:\s+bar)?|search\s+(?:on\s+)?(?:this|the)\s+page|abr(?:e|ir|a)\s+(?:la\s+)?barra\s+de\s+b[uú]squeda|buscar\s+en\s+(?:la|esta)\s+p[aá]gina)",
            r"(?P<back>(?:go\s+)?back|go\s+back\s+a\s+page|(?:ir\s+)?atr[aá]s|vuelve\s+atr[aá]s|volver(?:\s+atr[aá]s)?|regresar)",
            r"(?P<forward>go\s+forward|(?:ir\s+)?adelante|avanzar)",
            r"(?P<reload>(?:reload|refresh)(?:\s+(?:the|this)\s+page)?|(?:recarga|recargar|actualiza|actualizar)(?:\s+(?:la|esta)\s+p[aá]gina)?)",
            r"(?P<newtab>(?:open\s+)?(?:a\s+)?new\s+tab|(?:abr(?:e|ir|a)\s+)?(?:una\s+)?nueva\s+pesta[nñ]a)",
            r"(?P<undo>undo(?:\s+(?:that|it|this))?|deshac(?:er|e)(?:\s+eso)?)",
        ];
        Regex::new(&format!("^(?:{})$", parts.join("|"))).expect("valid regex")
    })
}

/// Browser process names as Windows reports them (lowercase, no `.exe`).
const BROWSER_NAMES: &[&str] = &[
    "chrome",
    "msedge",
    "edge",
    "firefox",
    "brave",
    "opera",
    "vivaldi",
    "arc",
    "zen",
    "librewolf",
    "waterfox",
    "floorp",
    "thorium",
    "whale",
    "duckduckgo",
    "chromium",
    "iexplore",
    "orion",
    "comet",
    "dia",
    "sigmaos",
];

/// True when `app` (the front app as the computer reports it, such as
/// `chrome.exe (Inbox - Google Chrome)`) is a known web browser.
pub fn is_browser(app: Option<&str>) -> bool {
    let Some(app) = app else {
        return false;
    };
    let name = app.trim();
    // "process (window title)": the process decides, not the title.
    let name = name.split_once(" (").map(|(p, _)| p).unwrap_or(name);
    let name = name.trim().to_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name).trim();
    static FAMILY: OnceLock<Regex> = OnceLock::new();
    BROWSER_NAMES.contains(&name)
        || re(
            &FAMILY,
            r"^(?:google\s+chrome|chromium|microsoft\s+edge|mozilla\s+firefox|firefox|brave(?:\s+browser)?|opera)(?:\s.*)?$",
        )
        .is_match(name)
}

/// Exact local shortcuts, before any other intent. None when the phrase is
/// longer, quoted, or not one of these chords. Find, back, forward, reload
/// and new tab mean something else outside a browser (Ctrl+R replies in
/// Outlook, Ctrl+F forwards there, Alt+Left moves a word in some editors),
/// so they run here only when `app` is a known browser; anywhere else the
/// phrase goes to the model (`Some(None)`). Undo is the same everywhere.
fn shortcut(low: &str, app: Option<&str>) -> Option<Option<Intent>> {
    if has_quote(low) {
        return None;
    }
    let low = low.trim_start_matches(['¡', '¿']).trim();
    let caps = shortcut_regex().captures(low)?;
    let browser_only = ["find", "back", "forward", "reload", "newtab"]
        .iter()
        .any(|g| caps.name(g).is_some());
    if browser_only && !is_browser(app) {
        // Not here, and not as anything else either: "open the find bar"
        // must not become `open "find bar"`.
        return Some(None);
    }
    let keys: &[&str] = if caps.name("find").is_some() {
        &["control", "f"]
    } else if caps.name("back").is_some() {
        &["alt", "left"]
    } else if caps.name("forward").is_some() {
        &["alt", "right"]
    } else if caps.name("reload").is_some() {
        &["control", "r"]
    } else if caps.name("newtab").is_some() {
        &["control", "t"]
    } else if caps.name("undo").is_some() {
        &["control", "z"]
    } else {
        return None;
    };
    Some(Some(press(keys)))
}

/// The instant command `text` asks for, or None (send it to the model).
/// `last_scroll` is (time, dx, dy) of the last scroll in this session.
/// `app` is the app input goes to (None: unknown).
pub fn matches(
    text: &str,
    last_scroll: Option<(f64, i64, i64)>,
    now: f64,
    app: Option<&str>,
) -> Option<Intent> {
    if text.trim().contains('\n') || text.chars().count() > MAX_TYPE_CHARS + 16 {
        return None;
    }
    // Links keep a trailing "." or "!". Shortcuts and the other intents do not.
    let request = strip_polite(text);
    if let Some(link) = open_explicit_link(&request) {
        return Some(Intent::Open(link));
    }
    let s = finish(&request);
    if s.is_empty() {
        return None;
    }
    let low = s.to_lowercase();
    if let Some(intent) = shortcut(&low, app) {
        return intent;
    }
    // Split the verb on any whitespace, not only a space: pasted or dictated
    // text may carry a tab or a no-break space after it ("press\tctrl+t").
    let (verb, rest) = s.split_once(char::is_whitespace).unwrap_or((&s, ""));
    let verb = verb.to_lowercase();
    let rest = rest.trim();

    if verb == "type" && !rest.is_empty() {
        let body = match quoted(rest) {
            Some(q) => q,
            None => {
                if article(rest) || tasky(rest) {
                    return None; // "type a reply to Anna" goes to the model
                }
                rest.to_string()
            }
        };
        if body.is_empty()
            || body.chars().count() > MAX_TYPE_CHARS
            || body.contains('\n')
            || !printable(&body)
        {
            return None;
        }
        return Some(Intent::Type(body));
    }

    if verb == "open" && !rest.is_empty() {
        static THE: OnceLock<Regex> = OnceLock::new();
        static APP: OnceLock<Regex> = OnceLock::new();
        static FOLDER: OnceLock<Regex> = OnceLock::new();
        static NAME: OnceLock<Regex> = OnceLock::new();
        let name = re(&THE, r"(?i)^(the|my)\s+")
            .replace(rest, "")
            .trim()
            .to_string();
        let name = re(&APP, r"(?i)\s+(app|application)$")
            .replace(&name, "")
            .trim()
            .to_string();
        let name = re(&FOLDER, r"(?i)\s+folder$")
            .replace(&name, "")
            .trim()
            .to_string();
        let lower = name.to_lowercase();
        // A named window or tab ("open the report window") is not an app:
        // the planner finds it.
        if lower.ends_with(" window") || lower.ends_with(" tab") {
            return None;
        }
        if name.is_empty()
            || name.chars().count() > MAX_OPEN_CHARS
            || name.split_whitespace().count() > 4
            || !re(&NAME, r"^[\w .'&+~/-]+$").is_match(&name)
            || article(&name)
            || tasky(&name)
            || [
                "tab",
                "window",
                "it",
                "this",
                "that",
                "up",
                "a new tab",
                "new tab",
            ]
            .contains(&lower.as_str())
        {
            return None;
        }
        // "open example.com." loses the sentence dot before this runs.
        return Some(Intent::Open(instant_link(&name).unwrap_or(name)));
    }

    static SCROLL: OnceLock<Regex> = OnceLock::new();
    if let Some(m) = re(
        &SCROLL,
        r"^scroll\s+(up|down)(?:\s+(?:by\s+)?(\d{1,3})(?:\s+(?:times|notches|steps|lines))?|\s+(a\s+(?:little\s+)?bit|a\s+little|a\s+lot|more))?$",
    )
    .captures(&low)
    {
        let sign = if &m[1] == "down" { 1 } else { -1 };
        let mut notches = DEFAULT_NOTCHES;
        if let Some(n) = m.get(2) {
            notches = n.as_str().parse().ok()?;
            if !(1..=MAX_NOTCHES).contains(&notches) {
                return None;
            }
        } else if let Some(w) = m.get(3) {
            let w = w.as_str();
            notches = if w.contains("lot") { 8 } else if w == "more" { DEFAULT_NOTCHES } else { 1 };
        }
        return Some(Intent::Scroll { dy: sign * notches * NOTCH_PX });
    }

    static TAB: OnceLock<Regex> = OnceLock::new();
    if let Some(m) = re(
        &TAB,
        r"^(?:(?:go|switch)\s+to\s+)?(?:the\s+)?(next|previous|prev)\s+tab$",
    )
    .captures(&low)
    {
        let keys: &[&str] = if &m[1] == "next" {
            &["control", "tab"]
        } else {
            &["control", "shift", "tab"]
        };
        return Some(Intent::Press(keys.iter().map(|s| s.to_string()).collect()));
    }

    static ZOOM: OnceLock<Regex> = OnceLock::new();
    if let Some(m) = re(&ZOOM, r"^zoom\s+(in|out)$").captures(&low) {
        let k = if &m[1] == "in" { "=" } else { "-" };
        return Some(Intent::Press(vec!["control".into(), k.into()]));
    }

    if verb == "press" && !rest.is_empty() {
        static THE: OnceLock<Regex> = OnceLock::new();
        static KEY: OnceLock<Regex> = OnceLock::new();
        let chord = re(&THE, r"(?i)^(the\s+)").replace(rest, "").to_string();
        let chord = re(&KEY, r"(?i)\s+(key|keys)$")
            .replace(&chord, "")
            .trim()
            .to_string();
        let words: Vec<&str> = chord
            .split(|c: char| c == '+' || c.is_whitespace())
            .filter(|w| !w.is_empty())
            .collect();
        if words.is_empty() || words.len() > 5 {
            return None;
        }
        return parse_combo(&words.join("+")).map(Intent::Press);
    }

    static CLICK: OnceLock<Regex> = OnceLock::new();
    if let Some(m) = re(
        &CLICK,
        r"^(?:(double|right)[\s-]+)?click(?:\s+(?:here|there|it|that))?$",
    )
    .captures(&low)
    {
        return Some(match m.get(1).map(|g| g.as_str()) {
            Some("double") => Intent::Click {
                right: false,
                count: 2,
            },
            Some("right") => Intent::Click {
                right: true,
                count: 1,
            },
            _ => Intent::Click {
                right: false,
                count: 1,
            },
        });
    }

    static REPEAT: OnceLock<Regex> = OnceLock::new();
    if let Some(m) = re(
        &REPEAT,
        r"^(?:(again|once\s+more|one\s+more\s+time|keep\s+going|keep\s+scrolling|scroll\s+more|more)|((?:a\s+)?(?:little|tiny|bit|wee)(?:\s+bit)?\s+more))$",
    )
    .captures(&low)
        && let Some((t, dx, dy)) = last_scroll
        && (0.0..=REPEAT_WINDOW_S).contains(&(now - t))
        && (dx != 0 || dy != 0)
    {
        return Some(Intent::Repeat { dx, dy, scale: if m.get(2).is_some() { 0.5 } else { 1.0 } });
    }
    None
}

fn scaled(v: i64, k: f64) -> i64 {
    if v == 0 {
        return 0;
    }
    let mag = ((v.abs() as f64 * k).round() as i64).max(40);
    mag * v.signum()
}

/// Command lines for `intent` on a `width` x `height` frame. `pointer` is the
/// user's pointer in frame pixels (None when unknown or off the frame).
pub fn plan(
    intent: &Intent,
    width: i64,
    height: i64,
    pointer: Option<(i64, i64)>,
) -> Result<Vec<String>, String> {
    if width <= 0 || height <= 0 {
        return Err("no screen frame yet".into());
    }
    let pointer = pointer.filter(|(x, y)| (0..width).contains(x) && (0..height).contains(y));
    let (x, y) = pointer.unwrap_or((width / 2, height / 2));
    Ok(match intent {
        Intent::Scroll { dy } => vec![format!("scroll {x} {y} 0 {dy}")],
        Intent::Repeat { dx, dy, scale } => vec![format!(
            "scroll {x} {y} {} {}",
            scaled(*dx, *scale),
            scaled(*dy, *scale)
        )],
        Intent::Press(keys) => vec![format!("press {}", keys.join("+"))],
        Intent::Type(t) => vec![format!("type {}", quote(t))],
        Intent::Open(n) => vec![format!("open {}", quote(n))],
        Intent::Click { right, count } => {
            if pointer.is_none() {
                return Err("Point at what to click, then say \u{201c}click\u{201d}: the pointer is not over the screen OpenDive sees.".into());
            }
            if *count == 2 {
                vec![format!("double {x} {y}")]
            } else {
                vec![format!(
                    "click {x} {y}{}",
                    if *right { " right" } else { "" }
                )]
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(s: &str) -> Option<Intent> {
        matches(s, None, 0.0, Some("chrome.exe (New Tab - Google Chrome)"))
    }

    #[test]
    fn matches_simple_phrases() {
        assert_eq!(m("open Notepad"), Some(Intent::Open("Notepad".into())));
        assert_eq!(
            m("please open the Downloads folder."),
            Some(Intent::Open("Downloads".into()))
        );
        assert_eq!(m("scroll down"), Some(Intent::Scroll { dy: 360 }));
        assert_eq!(m("scroll up 5 times"), Some(Intent::Scroll { dy: -600 }));
        assert_eq!(m("scroll down a lot"), Some(Intent::Scroll { dy: 960 }));
        assert_eq!(
            m("next tab"),
            Some(Intent::Press(vec!["control".into(), "tab".into()]))
        );
        assert_eq!(
            m("zoom in"),
            Some(Intent::Press(vec!["control".into(), "=".into()]))
        );
        assert_eq!(
            m("press ctrl t"),
            Some(Intent::Press(vec!["control".into(), "t".into()]))
        );
        assert_eq!(
            m("press the enter key"),
            Some(Intent::Press(vec!["return".into()]))
        );
        assert_eq!(
            m("double click"),
            Some(Intent::Click {
                right: false,
                count: 2
            })
        );
        assert_eq!(
            m("right-click here"),
            Some(Intent::Click {
                right: true,
                count: 1
            })
        );
        assert_eq!(
            m("type hello world"),
            Some(Intent::Type("hello world".into()))
        );
        assert_eq!(
            m("type \"a reply to Anna\""),
            Some(Intent::Type("a reply to Anna".into()))
        );
    }

    #[test]
    fn leaves_tasks_to_the_model() {
        assert_eq!(m("open the settings and turn on dark mode"), None);
        assert_eq!(m("type a reply to Anna"), None);
        assert_eq!(m("scroll down 99"), None);
        assert_eq!(m("find the cheapest flight"), None);
        assert_eq!(m("again"), None, "nothing to repeat");
    }

    fn chord(keys: &[&str]) -> Intent {
        Intent::Press(keys.iter().map(|s| (*s).to_string()).collect())
    }

    #[test]
    fn local_shortcuts_before_other_intents() {
        let find = chord(&["control", "f"]);
        let back = chord(&["alt", "left"]);
        let forward = chord(&["alt", "right"]);
        let reload = chord(&["control", "r"]);
        let tab = chord(&["control", "t"]);
        let undo = chord(&["control", "z"]);
        for phrase in [
            "find",
            "Find on this page",
            "find in the page",
            "Open the find bar.",
            "show the find bar",
            "search this page",
            "search on the page",
            "Abre la barra de búsqueda",
            "abre la barra de busqueda",
            "abrir la barra de búsqueda",
            "buscar en esta página",
            "buscar en la pagina",
        ] {
            assert_eq!(m(phrase), Some(find.clone()), "{phrase}");
        }
        for phrase in [
            "go back",
            "back",
            "go back a page",
            "ir atrás",
            "Atrás",
            "atras",
            "vuelve atrás",
            "volver",
            "volver atrás",
            "regresar",
        ] {
            assert_eq!(m(phrase), Some(back.clone()), "{phrase}");
        }
        for phrase in ["go forward", "ir adelante", "adelante", "avanzar"] {
            assert_eq!(m(phrase), Some(forward.clone()), "{phrase}");
        }
        for phrase in [
            "reload",
            "refresh",
            "Reload the page",
            "refresh this page",
            "recarga",
            "recargar la página",
            "actualiza",
            "actualizar esta pagina",
        ] {
            assert_eq!(m(phrase), Some(reload.clone()), "{phrase}");
        }
        for phrase in [
            "new tab",
            "a new tab",
            "open a new tab",
            "open new tab",
            "nueva pestaña",
            "una nueva pestaña",
            "abre una nueva pestana",
            "abrir una nueva pestaña",
        ] {
            assert_eq!(m(phrase), Some(tab.clone()), "{phrase}");
        }
        for phrase in [
            "undo",
            "undo that",
            "undo it",
            "Undo this",
            "Undo that, please",
            "deshacer",
            "deshace eso",
        ] {
            assert_eq!(m(phrase), Some(undo.clone()), "{phrase}");
        }
        assert_eq!(plan(&find, 20, 10, None).unwrap(), vec!["press control+f"]);
        assert_eq!(plan(&back, 20, 10, None).unwrap(), vec!["press alt+left"]);
        assert_eq!(
            plan(&forward, 20, 10, None).unwrap(),
            vec!["press alt+right"]
        );
    }

    #[test]
    fn longer_quoted_and_bare_forward_go_to_the_model() {
        for phrase in [
            "forward",
            "forward this to Anna",
            "find the cheapest flight",
            "find Jev on this page",
            "go back to the inbox",
            "go back and close it",
            "undo the last three edits",
            "reload the app",
            "new tab with gmail",
            "\"undo\"",
            "search 'undo'",
            "search 'this page'",
            "\u{201c}go back\u{201d}",
            "¡Deshaz eso!",
            "¿Puedes volver atrás?",
        ] {
            assert_eq!(m(phrase), None, "{phrase}");
        }
    }

    #[test]
    fn open_explicit_links_and_local_names() {
        assert_eq!(
            m("open example.com"),
            Some(Intent::Open("https://example.com".into()))
        );
        assert_eq!(
            m("open example.com."),
            Some(Intent::Open("https://example.com".into()))
        );
        assert_eq!(
            m("Open github.com/trending"),
            Some(Intent::Open("https://github.com/trending".into()))
        );
        assert_eq!(
            m("please open \"example.com/path?q=one\""),
            Some(Intent::Open("https://example.com/path?q=one".into()))
        );
        assert_eq!(
            m("open http://example.org:8080/a"),
            Some(Intent::Open("http://example.org:8080/a".into()))
        );
        assert_eq!(
            m("open https://example.org/a!"),
            Some(Intent::Open("https://example.org/a!".into()))
        );
        assert_eq!(
            m("open HTTPS://example.org"),
            Some(Intent::Open("HTTPS://example.org".into()))
        );
        assert_eq!(
            m("open example.org:8443/path"),
            Some(Intent::Open("https://example.org:8443/path".into()))
        );
        assert_eq!(
            m("open mailto:me@example.org?subject=Hi"),
            Some(Intent::Open("mailto:me@example.org?subject=Hi".into()))
        );
        assert_eq!(m("open Notes.exe"), Some(Intent::Open("Notes.exe".into())));
        assert_eq!(
            m("open com.apple.Notes"),
            Some(Intent::Open("com.apple.Notes".into()))
        );
        assert_eq!(m("open notes.pdf"), Some(Intent::Open("notes.pdf".into())));
        assert_eq!(
            m("open readme.txt"),
            Some(Intent::Open("readme.txt".into()))
        );
        assert_eq!(m("open example.com and find the docs"), None);
        // Other schemes are not an instant open; the parser rejects those lines.
        assert_eq!(m("open file:///tmp/secret"), None);
        assert_eq!(m("open javascript:alert(1)"), None);
        assert_eq!(m("open data:text/plain,hi"), None);
        // A bad https link is left as written so the parser can reject it.
        assert_eq!(
            m("open https://user@example.org"),
            Some(Intent::Open("https://user@example.org".into()))
        );
        assert_eq!(
            plan(&m("open example.com").unwrap(), 10, 10, None).unwrap(),
            vec!["open \"https://example.com\""]
        );
    }

    #[test]
    fn repeat_and_plans() {
        let r = matches("a little more", Some((10.0, 0, 360)), 12.0, None).unwrap();
        assert_eq!(
            r,
            Intent::Repeat {
                dx: 0,
                dy: 360,
                scale: 0.5
            }
        );
        assert_eq!(
            plan(&r, 100, 100, None).unwrap(),
            vec!["scroll 50 50 0 180"]
        );
        assert_eq!(
            matches("again", Some((10.0, 0, 360)), 30.0, None),
            None,
            "too late"
        );
        assert_eq!(
            plan(
                &Intent::Click {
                    right: true,
                    count: 1
                },
                100,
                100,
                Some((5, 6))
            )
            .unwrap(),
            vec!["click 5 6 right"]
        );
        assert!(
            plan(
                &Intent::Click {
                    right: false,
                    count: 1
                },
                100,
                100,
                Some((500, 6))
            )
            .is_err()
        );
        assert_eq!(
            plan(&Intent::Type("x\"y".into()), 10, 10, None).unwrap(),
            vec!["type \"x\\\"y\""]
        );
    }

    #[test]
    fn browser_shortcuts_run_only_in_a_browser() {
        for app in [
            Some("chrome.exe (Inbox - Google Chrome)"),
            Some("msedge.exe"),
            Some("firefox"),
            Some("Brave Browser"),
            Some("Google Chrome Canary"),
        ] {
            assert!(is_browser(app), "{app:?}");
            assert!(matches("go back", None, 0.0, app).is_some(), "{app:?}");
        }
        for app in [
            None,
            Some("OUTLOOK.EXE (Inbox - Outlook)"),
            Some("notepad.exe (chrome notes.txt - Notepad)"),
            Some("Code.exe (main.rs)"),
        ] {
            assert!(!is_browser(app), "{app:?}");
            for phrase in [
                "go back",
                "reload",
                "find",
                "new tab",
                "go forward",
                "open the find bar",
            ] {
                assert_eq!(matches(phrase, None, 0.0, app), None, "{phrase} in {app:?}");
            }
            // Undo is the same everywhere.
            assert_eq!(
                matches("undo", None, 0.0, app),
                Some(Intent::Press(vec!["control".into(), "z".into()]))
            );
        }
    }

    #[test]
    fn a_named_window_or_tab_goes_to_the_model() {
        assert_eq!(m("open the budget window"), None);
        assert_eq!(m("open my email tab"), None);
        assert_eq!(m("open notepad"), Some(Intent::Open("notepad".into())));
    }

    #[test]
    fn the_verb_splits_on_any_whitespace() {
        let t = Some(Intent::Press(vec!["control".into(), "t".into()]));
        assert_eq!(m("press\tctrl+t"), t);
        assert_eq!(m("press\u{a0}ctrl+t"), t);
        assert_eq!(m("type\u{a0}hello"), Some(Intent::Type("hello".into())));
        let double = Some(Intent::Click {
            right: false,
            count: 2,
        });
        assert_eq!(m("double  click"), double);
        assert_eq!(m("double-click here"), double);
        assert_eq!(
            m("right\tclick"),
            Some(Intent::Click {
                right: true,
                count: 1
            })
        );
    }
}
