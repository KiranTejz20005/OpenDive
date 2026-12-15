//! Line-command grammar, incremental parser and validation.
//!
//! One command per line; a line runs as soon as its newline arrives.
//!
//! ```text
//! move X Y            click X Y [left|right|middle] [xN]     double X Y
//! drag X1 Y1 X2 Y2    scroll X Y DX DY                        type "text"
//! press KEY[+KEY]     hold KEY | release KEY                  wait MS
//! hold mouse [left|right|middle] | release mouse
//! inspect X Y W H     say "short spoken reply"                done "summary"
//! task add "..." | task activate ID | task done ID | note "..."
//! open "Notepad" | open "Downloads"
//! press #N | click #N  type #N "text"  focus #N   (accessibility element N)
//! point X Y ["label"] | point #N ["label"]        (Guide: show, never act)
//! circle X Y R    arrow X1 Y1 X2 Y2    highlight X Y W H    clear   (overlay ink)
//! ```
//!
//! Coordinates are screenshot pixels, or a 0-1000 grid for models that write
//! that (Gemini); grid lines are validated on the grid and rewritten in pixels.
//! The parser is lenient with what models actually write: bullets, numbering,
//! backticks, code fences, commas between numbers, `click(10, 20)` and smart
//! quotes. Prose lines that do not start with a verb are ignored.
//!
//!

use std::sync::OnceLock;

use regex_lite::Regex;

use crate::elements::{Element, ElementTable};
use crate::keys::{is_modifier, normalize_key, parse_combo};

pub const MAX_WAIT_MS: i64 = 10_000;
pub const MAX_TYPE_CHARS: usize = 2_000;
pub const MAX_POINT_CHARS: usize = 200;
pub const MAX_OPEN_CHARS: usize = 200;
pub const MAX_LABEL_CHARS: usize = 120;
pub const MAX_ELEMENT_ID: u32 = 100_000;
pub const GRID: i64 = 1000;

const VERBS: &[&str] = &[
    "move",
    "click",
    "double",
    "drag",
    "scroll",
    "type",
    "press",
    "hold",
    "release",
    "wait",
    "inspect",
    "say",
    "done",
    "task",
    "note",
    "point",
    "focus",
    "open",
    "ink",
    "circle",
    "arrow",
    "highlight",
    "clear",
];
const INK_VERBS: &[&str] = &["circle", "arrow", "highlight", "clear"];
const STRING_VERBS: &[&str] = &["type", "say", "done", "note", "point", "open"];

fn alias(v: &str) -> &str {
    match v {
        "doubleclick" | "double_click" | "dblclick" => "double",
        "rightclick" | "right_click" => "click",
        "mouse_move" | "hover" => "move",
        "key" | "hotkey" | "keypress" => "press",
        "sleep" => "wait",
        "finish" => "done",
        "write" => "type",
        v => v,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

impl Button {
    pub fn name(self) -> &'static str {
        match self {
            Button::Left => "left",
            Button::Right => "right",
            Button::Middle => "middle",
        }
    }
    fn parse(s: &str) -> Option<Button> {
        match s {
            "left" => Some(Button::Left),
            "right" => Some(Button::Right),
            "middle" => Some(Button::Middle),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum TaskOp {
    Add(String),
    Activate(u64),
    Done(u64),
}

#[derive(Debug, Clone, PartialEq)]
pub enum HoldKey {
    Key(String),
    Mouse(Button),
    All,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Verb {
    Move {
        x: i64,
        y: i64,
    },
    Click {
        x: i64,
        y: i64,
        button: Button,
        count: u8,
    },
    Double {
        x: i64,
        y: i64,
    },
    Drag {
        x1: i64,
        y1: i64,
        x2: i64,
        y2: i64,
    },
    Scroll {
        x: i64,
        y: i64,
        dx: i64,
        dy: i64,
    },
    Type {
        text: String,
    },
    Press {
        keys: Vec<String>,
    },
    Hold(HoldKey),
    Release(HoldKey),
    Wait {
        ms: i64,
    },
    Inspect {
        x: i64,
        y: i64,
        w: i64,
        h: i64,
    },
    Say {
        text: String,
    },
    Done {
        text: String,
    },
    Note {
        text: String,
    },
    Task(TaskOp),
    /// Hand one mouse step to a pointer model (not available in this build:
    /// refused with feedback so the planner uses coordinates or elements).
    Point {
        text: String,
    },
    Open {
        text: String,
    },
    ElPress {
        n: u32,
        element: Element,
    },
    ElType {
        n: u32,
        element: Element,
        text: String,
    },
    ElFocus {
        n: u32,
        element: Element,
    },
    ElPoint {
        n: u32,
        element: Element,
        label: String,
    },
    PointAt {
        x: i64,
        y: i64,
        label: String,
    },
    Circle {
        x: i64,
        y: i64,
        r: i64,
    },
    Arrow {
        x1: i64,
        y1: i64,
        x2: i64,
        y2: i64,
    },
    Highlight {
        x: i64,
        y: i64,
        w: i64,
        h: i64,
    },
    Clear,
}

impl Verb {
    /// Whether the command sends input or launches something.
    pub fn mutates(&self) -> bool {
        matches!(
            self,
            Verb::Move { .. }
                | Verb::Click { .. }
                | Verb::Double { .. }
                | Verb::Drag { .. }
                | Verb::Scroll { .. }
                | Verb::Type { .. }
                | Verb::Press { .. }
                | Verb::Hold(_)
                | Verb::Open { .. }
                | Verb::ElPress { .. }
                | Verb::ElType { .. }
                | Verb::ElFocus { .. }
        )
    }

    /// The internal verb name, as the Python brain names it.
    pub fn name(&self) -> &'static str {
        match self {
            Verb::Move { .. } => "move",
            Verb::Click { .. } => "click",
            Verb::Double { .. } => "double",
            Verb::Drag { .. } => "drag",
            Verb::Scroll { .. } => "scroll",
            Verb::Type { .. } => "type",
            Verb::Press { .. } => "press",
            Verb::Hold(_) => "hold",
            Verb::Release(_) => "release",
            Verb::Wait { .. } => "wait",
            Verb::Inspect { .. } => "inspect",
            Verb::Say { .. } => "say",
            Verb::Done { .. } => "done",
            Verb::Note { .. } => "note",
            Verb::Task(_) => "task",
            Verb::Point { .. } => "point",
            Verb::Open { .. } => "open",
            Verb::ElPress { .. } => "el_press",
            Verb::ElType { .. } => "el_type",
            Verb::ElFocus { .. } => "el_focus",
            Verb::ElPoint { .. } => "el_point",
            Verb::PointAt { .. } => "point_at",
            Verb::Circle { .. } => "circle",
            Verb::Arrow { .. } => "arrow",
            Verb::Highlight { .. } => "highlight",
            Verb::Clear => "clear",
        }
    }

    /// Changes the outside world.
    pub fn mutating(&self) -> bool {
        matches!(
            self,
            Verb::Click { .. }
                | Verb::Double { .. }
                | Verb::Drag { .. }
                | Verb::Type { .. }
                | Verb::Press { .. }
                | Verb::Hold(_)
                | Verb::Scroll { .. }
                | Verb::Open { .. }
                | Verb::ElPress { .. }
                | Verb::ElType { .. }
                | Verb::ElFocus { .. }
        )
    }

    /// Moves or uses the system pointer.
    pub fn pointer(&self) -> bool {
        matches!(
            self,
            Verb::Move { .. }
                | Verb::Click { .. }
                | Verb::Double { .. }
                | Verb::Drag { .. }
                | Verb::Scroll { .. }
        ) || matches!(
            self,
            Verb::Hold(HoldKey::Mouse(_)) | Verb::Release(HoldKey::Mouse(_))
        )
    }

    /// Shows on the overlay, never acts.
    pub fn shows(&self) -> bool {
        matches!(
            self,
            Verb::PointAt { .. }
                | Verb::ElPoint { .. }
                | Verb::Circle { .. }
                | Verb::Arrow { .. }
                | Verb::Highlight { .. }
                | Verb::Clear
        )
    }

    /// Everything Guide mode lets through. Anything else is refused.
    pub fn guide_ok(&self) -> bool {
        self.shows()
            || matches!(
                self,
                Verb::Say { .. }
                    | Verb::Done { .. }
                    | Verb::Note { .. }
                    | Verb::Task(_)
                    | Verb::Wait { .. }
                    | Verb::Inspect { .. }
            )
    }

    pub fn element(&self) -> Option<&Element> {
        match self {
            Verb::ElPress { element, .. }
            | Verb::ElType { element, .. }
            | Verb::ElFocus { element, .. }
            | Verb::ElPoint { element, .. } => Some(element),
            _ => None,
        }
    }

    pub fn text(&self) -> Option<&str> {
        match self {
            Verb::Type { text } | Verb::ElType { text, .. } => Some(text),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Command {
    pub verb: Verb,
    pub raw: String,
    pub index: usize,
    /// The line as the model wrote it, when `raw` was rewritten (grid -> pixels).
    pub source: Option<String>,
}

impl Command {
    pub fn as_written(&self) -> &str {
        self.source.as_deref().unwrap_or(&self.raw)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rejected {
    pub raw: String,
    pub reason: String,
    pub index: usize,
}

#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Parsed {
    Cmd(Command),
    Bad(Rejected),
}

/// Double-quoted, with the escapes `unquote` reads.
pub fn quote(text: &str) -> String {
    let s = text
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\t', "\\t");
    format!("\"{s}\"")
}

/// What an element id stands for: `button "Send"`. Untrusted app text.
pub fn element_text(cmd: &Command) -> String {
    match cmd.verb.element() {
        None => String::new(),
        Some(el) => {
            let name = el.name();
            if name.is_empty() {
                el.role.clone()
            } else {
                format!(
                    "{} {}",
                    el.role,
                    quote(&name.chars().take(80).collect::<String>())
                )
            }
        }
    }
}

/// `press #12 (button "Send")` for confirmations and logs.
pub fn describe(cmd: &Command) -> String {
    let what = element_text(cmd);
    if what.is_empty() {
        cmd.raw.clone()
    } else {
        format!("{} ({what})", cmd.raw)
    }
}

fn printable(s: &str) -> bool {
    !s.chars().any(|c| c.is_control())
}

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).expect("valid regex"))
}

fn is_quote(c: char) -> bool {
    c == '"' || c == '\''
}

fn quoted(s: &str) -> bool {
    let c: Vec<char> = s.chars().collect();
    c.len() >= 2 && is_quote(c[0]) && c[c.len() - 1] == c[0]
}

pub fn unquote(text: &str) -> String {
    let s = text.trim();
    if !quoted(s) {
        return s.to_string();
    }
    let inner: Vec<char> = s.chars().collect();
    let inner = &inner[1..inner.len() - 1];
    let mut out = String::new();
    let mut i = 0;
    while i < inner.len() {
        let ch = inner[i];
        if ch == '\\' && i + 1 < inner.len() {
            match inner[i + 1] {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                '"' => out.push('"'),
                '\'' => out.push('\''),
                '\\' => out.push('\\'),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
            i += 2;
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn unterminated_quote(text: &str) -> bool {
    let s: Vec<char> = text.trim().chars().collect();
    if s.is_empty() || !is_quote(s[0]) {
        return false;
    }
    let mut i = 1;
    while i < s.len() {
        if s[i] == '\\' {
            i += 2;
            continue;
        }
        if s[i] == s[0] {
            return false;
        }
        i += 1;
    }
    true
}

fn clean(line: &str) -> String {
    static PREFIX: OnceLock<Regex> = OnceLock::new();
    static CALL: OnceLock<Regex> = OnceLock::new();
    let s: String = line
        .chars()
        .map(|c| match c {
            '\u{201c}' | '\u{201d}' | '\u{201e}' => '"',
            '\u{2018}' | '\u{2019}' => '\'',
            c => c,
        })
        .collect();
    let s = s.trim();
    let s = re(&PREFIX, r"^\s*(?:[-*•>]+\s*|\d+[.)]\s+|`+)?")
        .replace(s, "")
        .to_string();
    let s = s.trim_end_matches('`').trim().to_string();
    re(&CALL, r"^([A-Za-z_]+)\((.*)\)\s*;?$")
        .replace(&s, "$1 $2")
        .to_string()
}

fn is_num(t: &str) -> bool {
    static NUM: OnceLock<Regex> = OnceLock::new();
    re(&NUM, r"^-?\d+(?:\.\d+)?$").is_match(t)
}

fn starts_num(t: &str) -> bool {
    let t = t.strip_prefix('-').unwrap_or(t);
    t.chars().next().is_some_and(|c| c.is_ascii_digit())
}

fn nums(tokens: &[&str], n: usize) -> Option<Vec<i64>> {
    if tokens.len() < n {
        return None;
    }
    let mut out = Vec::new();
    for t in &tokens[..n] {
        if !is_num(t) {
            return None;
        }
        let v: f64 = t.parse().ok()?;
        if !(-(2f64.powi(31))..=2f64.powi(31) - 1.0).contains(&v) {
            return None;
        }
        out.push(round_half_even(v));
    }
    Some(out)
}

/// Python's round(): halves go to the even neighbour.
fn round_half_even(v: f64) -> i64 {
    let r = v.round();
    if (v - v.trunc()).abs() == 0.5 && (r as i64) % 2 != 0 {
        (r - v.signum()) as i64
    } else {
        r as i64
    }
}

fn tokens(rest: &str) -> Vec<&str> {
    rest.split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty())
        .collect()
}

/// An optional quoted label: Some("") when absent, None when malformed.
fn label(tail: &str) -> Option<String> {
    let mut tail = tail.trim();
    if let Some(t) = tail.strip_prefix(':') {
        tail = t.trim();
    }
    if tail.is_empty() {
        return Some(String::new());
    }
    if !quoted(tail) {
        return None;
    }
    let text = unquote(tail)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (text.chars().count() <= MAX_LABEL_CHARS && printable(&text)).then_some(text)
}

/// Splits `word rest` at the leading `[A-Za-z_]+` word (followed by a word boundary).
fn split_verb(s: &str) -> Option<(&str, &str)> {
    let end = s
        .find(|c: char| !(c.is_ascii_alphabetic() || c == '_'))
        .unwrap_or(s.len());
    if end == 0 {
        return None;
    }
    if let Some(c) = s[end..].chars().next()
        && (c.is_alphanumeric() || c == '_')
    {
        return None; // no word boundary: "click10"
    }
    Some((&s[..end], s[end..].trim()))
}

pub struct Ctx<'a> {
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub index: usize,
    pub elements: Option<&'a ElementTable>,
}

impl Ctx<'_> {
    fn in_bounds(&self, x: i64, y: i64) -> bool {
        match (self.width, self.height) {
            (Some(w), Some(h)) => 0 <= x && x < w && 0 <= y && y < h,
            _ => x >= 0 && y >= 0,
        }
    }
}

/// Parse one line. None for blank lines and prose.
pub fn parse_line(line: &str, ctx: &Ctx) -> Option<Parsed> {
    let s = clean(line);
    if s.is_empty() || s.starts_with('#') || s.starts_with("//") {
        return None;
    }
    let (word, rest) = split_verb(&s)?;
    let verb_raw = word.to_lowercase();
    let mut verb = alias(&verb_raw).to_string();
    if !VERBS.contains(&verb.as_str()) {
        return None;
    }
    let capital = word.chars().next().is_some_and(|c| c.is_uppercase());
    let raw = s.clone();
    let index = ctx.index;
    let bad = |reason: &str| {
        Some(Parsed::Bad(Rejected {
            raw: raw.clone(),
            reason: reason.to_string(),
            index,
        }))
    };
    let ok = |v: Verb| {
        Some(Parsed::Cmd(Command {
            verb: v,
            raw: raw.clone(),
            index,
            source: None,
        }))
    };
    let mut rest = rest.to_string();

    if verb == "ink" {
        match split_verb(&rest) {
            Some((sub, tail)) if INK_VERBS.contains(&sub.to_lowercase().as_str()) => {
                verb = sub.to_lowercase();
                rest = tail.to_string();
            }
            _ => {
                return if capital {
                    None
                } else {
                    bad("ink needs circle, arrow, highlight or clear")
                };
            }
        }
    }

    if verb == "focus"
        || (["press", "click", "type", "point"].contains(&verb.as_str()) && rest.starts_with('#'))
    {
        return element_line(&verb, &verb_raw, capital, &rest, &raw, ctx);
    }

    if verb == "point" && starts_num(&rest) {
        static PT: OnceLock<Regex> = OnceLock::new();
        let caps = re(&PT, r"^(-?\d+(?:\.\d+)?)[\s,]+(-?\d+(?:\.\d+)?)((?s:.*))$").captures(&rest);
        let Some(c) = caps else {
            return bad("point needs X Y: point X Y \"label\"");
        };
        let Some(xy) = nums(&[c.get(1).unwrap().as_str(), c.get(2).unwrap().as_str()], 2) else {
            return bad("point needs X Y: point X Y \"label\"");
        };
        if !ctx.in_bounds(xy[0], xy[1]) {
            return bad(&format!("point {},{} outside screenshot", xy[0], xy[1]));
        }
        let Some(lab) = label(c.get(3).unwrap().as_str()) else {
            return bad("point X Y takes an optional quoted label: point X Y \"label\"");
        };
        return ok(Verb::PointAt {
            x: xy[0],
            y: xy[1],
            label: lab,
        });
    }

    if INK_VERBS.contains(&verb.as_str()) {
        return ink_line(&verb, &rest, &raw, ctx);
    }

    if STRING_VERBS.contains(&verb.as_str()) {
        if !quoted(&rest) && capital {
            return None; // "Type the query into..." is prose
        }
        let mut r = rest.as_str();
        if let Some(t) = r.strip_prefix(':') {
            r = t.trim();
        }
        if unterminated_quote(r) {
            return bad("unterminated quoted string");
        }
        let text = unquote(r);
        return match verb.as_str() {
            "type" => {
                if text.is_empty() {
                    bad("type needs text")
                } else if text.chars().count() > MAX_TYPE_CHARS {
                    bad(&format!("type text longer than {MAX_TYPE_CHARS} chars"))
                } else {
                    ok(Verb::Type { text })
                }
            }
            "point" => {
                if text.trim().is_empty()
                    || text.chars().count() > MAX_POINT_CHARS
                    || !printable(&text)
                {
                    bad(&format!(
                        "point needs one short instruction (1-{MAX_POINT_CHARS} printable chars)"
                    ))
                } else {
                    ok(Verb::Point { text })
                }
            }
            "open" => {
                if text.trim().is_empty()
                    || text.chars().count() > MAX_OPEN_CHARS
                    || !printable(&text)
                {
                    bad(&format!(
                        "open needs an app or folder name (1-{MAX_OPEN_CHARS} printable chars)"
                    ))
                } else {
                    ok(Verb::Open { text })
                }
            }
            "say" => ok(Verb::Say { text }),
            "done" => ok(Verb::Done { text }),
            _ => ok(Verb::Note { text }),
        };
    }

    let toks = tokens(&rest);
    let first_num = toks.first().is_some_and(|t| starts_num(t));
    match verb.as_str() {
        "move" | "double" => {
            let Some(xy) = nums(&toks, 2) else {
                return if first_num {
                    bad(&format!("{verb} needs X Y"))
                } else {
                    None
                };
            };
            if !ctx.in_bounds(xy[0], xy[1]) {
                return bad(&format!("point {},{} outside screenshot", xy[0], xy[1]));
            }
            if verb == "move" {
                ok(Verb::Move { x: xy[0], y: xy[1] })
            } else {
                ok(Verb::Double { x: xy[0], y: xy[1] })
            }
        }
        "click" => {
            let Some(xy) = nums(&toks, 2) else {
                return if first_num {
                    bad("click needs X Y")
                } else {
                    None
                };
            };
            if !ctx.in_bounds(xy[0], xy[1]) {
                return bad(&format!("point {},{} outside screenshot", xy[0], xy[1]));
            }
            let mut button = if verb_raw == "rightclick" || verb_raw == "right_click" {
                Button::Right
            } else {
                Button::Left
            };
            let mut count = 1u8;
            for t in &toks[2..] {
                let tl = t.to_lowercase();
                if let Some(b) = Button::parse(&tl) {
                    button = b;
                } else if tl.len() == 2
                    && tl.starts_with('x')
                    && matches!(&tl[1..], "1" | "2" | "3")
                {
                    count = tl[1..].parse().unwrap();
                } else {
                    return bad(&format!("unknown click option '{t}'"));
                }
            }
            ok(Verb::Click {
                x: xy[0],
                y: xy[1],
                button,
                count,
            })
        }
        "drag" => {
            let Some(v) = nums(&toks, 4) else {
                return bad("drag needs X1 Y1 X2 Y2");
            };
            if !(ctx.in_bounds(v[0], v[1]) && ctx.in_bounds(v[2], v[3])) {
                return bad("drag point outside screenshot");
            }
            ok(Verb::Drag {
                x1: v[0],
                y1: v[1],
                x2: v[2],
                y2: v[3],
            })
        }
        "scroll" => {
            let Some(v) = nums(&toks, 4) else {
                return bad("scroll needs X Y DX DY");
            };
            if !ctx.in_bounds(v[0], v[1]) {
                return bad("scroll point outside screenshot");
            }
            ok(Verb::Scroll {
                x: v[0],
                y: v[1],
                dx: v[2],
                dy: v[3],
            })
        }
        "inspect" => {
            let Some(v) = nums(&toks, 4) else {
                return bad("inspect needs X Y W H");
            };
            if v[2] <= 0 || v[3] <= 0 {
                return bad("inspect needs positive W H");
            }
            ok(Verb::Inspect {
                x: v[0],
                y: v[1],
                w: v[2],
                h: v[3],
            })
        }
        "press" => {
            if toks.is_empty() {
                return bad("press needs KEY[+KEY]");
            }
            let combo = if rest.contains('+') {
                parse_combo(&rest.replace(' ', ""))
            } else {
                parse_combo(toks[0])
            };
            match combo {
                Some(keys) => ok(Verb::Press { keys }),
                None => bad(&format!("unknown key in '{rest}'")),
            }
        }
        "hold" | "release" => {
            if toks.is_empty() {
                return bad(&format!("{verb} needs KEY"));
            }
            let hk = if toks[0].eq_ignore_ascii_case("mouse") {
                let b = toks
                    .get(1)
                    .map(|s| s.to_lowercase())
                    .unwrap_or_else(|| "left".into());
                match Button::parse(&b) {
                    Some(b) => HoldKey::Mouse(b),
                    None => return bad(&format!("unknown mouse button '{}'", toks[1])),
                }
            } else {
                match normalize_key(toks[0]) {
                    Some(k) => HoldKey::Key(k),
                    None if verb == "release" && toks[0].eq_ignore_ascii_case("all") => {
                        HoldKey::All
                    }
                    None => return bad(&format!("unknown key '{}'", toks[0])),
                }
            };
            if verb == "hold" {
                ok(Verb::Hold(hk))
            } else {
                ok(Verb::Release(hk))
            }
        }
        "wait" => {
            let Some(v) = nums(&toks, 1) else {
                return bad("wait needs MS");
            };
            if !(0..=MAX_WAIT_MS).contains(&v[0]) {
                return bad(&format!("wait must be 0-{MAX_WAIT_MS} ms"));
            }
            ok(Verb::Wait { ms: v[0] })
        }
        "task" => {
            let (sub, tail) = rest.split_once(' ').unwrap_or((rest.as_str(), ""));
            match sub.to_lowercase().as_str() {
                "add" => {
                    if unterminated_quote(tail) {
                        return bad("unterminated quoted string");
                    }
                    let text = unquote(tail);
                    if text.is_empty() {
                        bad("task add needs text")
                    } else {
                        ok(Verb::Task(TaskOp::Add(text)))
                    }
                }
                s @ ("activate" | "done") => {
                    let tid = tail.trim().trim_matches('"');
                    if tid.is_empty() || tid.len() > 18 || !tid.chars().all(|c| c.is_ascii_digit())
                    {
                        return bad(&format!("task {s} needs a numeric ID"));
                    }
                    let id: u64 = tid.parse().unwrap();
                    ok(Verb::Task(if s == "activate" {
                        TaskOp::Activate(id)
                    } else {
                        TaskOp::Done(id)
                    }))
                }
                _ => bad("task needs add|activate|done"),
            }
        }
        _ => None,
    }
}

fn element_line(
    verb: &str,
    verb_raw: &str,
    capital: bool,
    rest: &str,
    raw: &str,
    ctx: &Ctx,
) -> Option<Parsed> {
    let index = ctx.index;
    let bad = |reason: String| {
        Some(Parsed::Bad(Rejected {
            raw: raw.to_string(),
            reason,
            index,
        }))
    };
    static EL: OnceLock<Regex> = OnceLock::new();
    let Some(c) = re(&EL, r"^#(\d{1,6})\b((?s:.*))$").captures(rest) else {
        return if capital {
            None
        } else {
            bad(format!("{verb} needs #N (an element id from the table)"))
        };
    };
    let n: u32 = c.get(1).unwrap().as_str().parse().unwrap();
    let tail = c.get(2).unwrap().as_str().trim();
    if !(1..=MAX_ELEMENT_ID).contains(&n) {
        return bad(format!("no element #{n} in the table"));
    }
    enum K {
        Point(String),
        Press,
        Focus,
        Type(String),
    }
    let kind = match verb {
        "point" => match label(tail) {
            Some(l) => K::Point(l),
            None => {
                return bad("point #N takes an optional quoted label: point #N \"label\"".into());
            }
        },
        "press" | "click" => {
            if verb_raw == "rightclick" || verb_raw == "right_click" || !tail.is_empty() {
                return bad(
                    "press #N takes no options; use coordinates for right or multiple clicks"
                        .into(),
                );
            }
            K::Press
        }
        "focus" => {
            if !tail.is_empty() {
                return bad("focus #N takes no options".into());
            }
            K::Focus
        }
        _ => {
            let t = tail.strip_prefix(':').map(str::trim).unwrap_or(tail);
            if !quoted(t) {
                return bad("type #N needs quoted text: type #N \"text\"".into());
            }
            let text = unquote(t);
            if text.is_empty() {
                return bad("type needs text".into());
            }
            if text.chars().count() > MAX_TYPE_CHARS {
                return bad(format!("type text longer than {MAX_TYPE_CHARS} chars"));
            }
            K::Type(text)
        }
    };
    let Some(table) = ctx.elements else {
        return bad("no element table this turn; use coordinates".into());
    };
    let Some(el) = table.get(n) else {
        return bad(format!("no element #{n} in the table"));
    };
    let element = el.clone();
    if matches!(kind, K::Press | K::Type(_)) && !el.enabled {
        return bad(format!("element #{n} is disabled"));
    }
    let (v, line) = match kind {
        K::Point(l) => {
            let line = format!("point #{n}")
                + &if l.is_empty() {
                    String::new()
                } else {
                    format!(" {}", quote(&l))
                };
            let label = if l.is_empty() {
                element.name().chars().take(MAX_LABEL_CHARS).collect()
            } else {
                l
            };
            (Verb::ElPoint { n, element, label }, line)
        }
        K::Press => (Verb::ElPress { n, element }, format!("press #{n}")),
        K::Focus => (Verb::ElFocus { n, element }, format!("focus #{n}")),
        K::Type(text) => {
            let line = format!("type #{n} {}", quote(&text));
            (Verb::ElType { n, element, text }, line)
        }
    };
    let source = (raw != line).then(|| raw.to_string());
    Some(Parsed::Cmd(Command {
        verb: v,
        raw: line,
        index,
        source,
    }))
}

fn ink_line(verb: &str, rest: &str, raw: &str, ctx: &Ctx) -> Option<Parsed> {
    let index = ctx.index;
    let bad = |reason: &str| {
        Some(Parsed::Bad(Rejected {
            raw: raw.to_string(),
            reason: reason.to_string(),
            index,
        }))
    };
    let ok = |v: Verb| {
        Some(Parsed::Cmd(Command {
            verb: v,
            raw: raw.to_string(),
            index,
            source: None,
        }))
    };
    if verb == "clear" {
        return if rest.is_empty() {
            ok(Verb::Clear)
        } else {
            None
        };
    }
    let toks = tokens(rest);
    if toks.is_empty() || !starts_num(toks[0]) {
        return None; // "Circle the total" is prose
    }
    let n = if verb == "circle" { 3 } else { 4 };
    let v = match nums(&toks, n) {
        Some(v) if toks.len() == n => v,
        _ => {
            return bad(match verb {
                "circle" => "circle needs X Y R",
                "arrow" => "arrow needs X1 Y1 X2 Y2",
                _ => "highlight needs X Y W H",
            });
        }
    };
    match verb {
        "circle" => {
            if !ctx.in_bounds(v[0], v[1]) {
                return bad(&format!(
                    "circle centre {},{} outside screenshot",
                    v[0], v[1]
                ));
            }
            if v[2] <= 0 {
                return bad("circle needs a positive R");
            }
            ok(Verb::Circle {
                x: v[0],
                y: v[1],
                r: v[2],
            })
        }
        "arrow" => {
            if !(ctx.in_bounds(v[0], v[1]) && ctx.in_bounds(v[2], v[3])) {
                return bad("arrow point outside screenshot");
            }
            if (v[0], v[1]) == (v[2], v[3]) {
                return bad("arrow needs two different points");
            }
            ok(Verb::Arrow {
                x1: v[0],
                y1: v[1],
                x2: v[2],
                y2: v[3],
            })
        }
        _ => {
            if !ctx.in_bounds(v[0], v[1]) {
                return bad(&format!(
                    "highlight corner {},{} outside screenshot",
                    v[0], v[1]
                ));
            }
            if v[2] <= 0 || v[3] <= 0 {
                return bad("highlight needs positive W H");
            }
            ok(Verb::Highlight {
                x: v[0],
                y: v[1],
                w: v[2],
                h: v[3],
            })
        }
    }
}

// ------------------------------------------------------------- coordinates

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Space {
    Pixels,
    Norm1000,
}

impl Space {
    pub fn by_model(model: &str) -> Space {
        if model.to_lowercase().contains("gemini") {
            Space::Norm1000
        } else {
            Space::Pixels
        }
    }
}

pub fn grid_to_px(value: i64, size: i64) -> i64 {
    let v = value.clamp(0, GRID - 1);
    ((v as f64 / GRID as f64 * size as f64) as i64).clamp(0, size - 1)
}

pub fn grid_len_to_px(value: i64, size: i64) -> i64 {
    ((value.clamp(0, GRID) as f64 / GRID as f64 * size as f64).round() as i64).max(1)
}

/// Canonical line for a coordinate command.
pub fn format_command(cmd: &Command) -> String {
    match &cmd.verb {
        Verb::Move { x, y } => format!("move {x} {y}"),
        Verb::Double { x, y } => format!("double {x} {y}"),
        Verb::Click {
            x,
            y,
            button,
            count,
        } => {
            format!(
                "click {x} {y} {}{}",
                button.name(),
                if *count > 1 {
                    format!(" x{count}")
                } else {
                    String::new()
                }
            )
        }
        Verb::Drag { x1, y1, x2, y2 } => format!("drag {x1} {y1} {x2} {y2}"),
        Verb::Scroll { x, y, dx, dy } => format!("scroll {x} {y} {dx} {dy}"),
        Verb::Inspect { x, y, w, h } => format!("inspect {x} {y} {w} {h}"),
        Verb::Highlight { x, y, w, h } => format!("highlight {x} {y} {w} {h}"),
        Verb::PointAt { x, y, label } => {
            format!("point {x} {y}")
                + &if label.is_empty() {
                    String::new()
                } else {
                    format!(" {}", quote(label))
                }
        }
        Verb::Circle { x, y, r } => format!("circle {x} {y} {r}"),
        Verb::Arrow { x1, y1, x2, y2 } => format!("arrow {x1} {y1} {x2} {y2}"),
        _ => cmd.raw.clone(),
    }
}

/// A command written on the 0-1000 grid, in frame pixels. Scroll amounts stay.
pub fn grid_to_frame(cmd: Command, w: i64, h: i64) -> Command {
    let p = |x: i64, y: i64| (grid_to_px(x, w), grid_to_px(y, h));
    let verb = match cmd.verb.clone() {
        Verb::Move { x, y } => {
            let (x, y) = p(x, y);
            Verb::Move { x, y }
        }
        Verb::Double { x, y } => {
            let (x, y) = p(x, y);
            Verb::Double { x, y }
        }
        Verb::Click {
            x,
            y,
            button,
            count,
        } => {
            let (x, y) = p(x, y);
            Verb::Click {
                x,
                y,
                button,
                count,
            }
        }
        Verb::Drag { x1, y1, x2, y2 } => {
            let (x1, y1) = p(x1, y1);
            let (x2, y2) = p(x2, y2);
            Verb::Drag { x1, y1, x2, y2 }
        }
        Verb::Scroll { x, y, dx, dy } => {
            let (x, y) = p(x, y);
            Verb::Scroll { x, y, dx, dy }
        }
        Verb::Inspect { x, y, w: iw, h: ih } => {
            let (x, y) = p(x, y);
            Verb::Inspect {
                x,
                y,
                w: grid_len_to_px(iw, w),
                h: grid_len_to_px(ih, h),
            }
        }
        Verb::Highlight { x, y, w: iw, h: ih } => {
            let (x, y) = p(x, y);
            Verb::Highlight {
                x,
                y,
                w: grid_len_to_px(iw, w),
                h: grid_len_to_px(ih, h),
            }
        }
        Verb::PointAt { x, y, label } => {
            let (x, y) = p(x, y);
            Verb::PointAt { x, y, label }
        }
        Verb::Circle { x, y, r } => {
            let (x, y) = p(x, y);
            Verb::Circle {
                x,
                y,
                r: grid_len_to_px(r, ((w + h) as f64 / 2.0).round() as i64),
            }
        }
        Verb::Arrow { x1, y1, x2, y2 } => {
            let (x1, y1) = p(x1, y1);
            let (x2, y2) = p(x2, y2);
            Verb::Arrow { x1, y1, x2, y2 }
        }
        other => return Command { verb: other, ..cmd },
    };
    let mut out = Command {
        verb,
        raw: cmd.raw.clone(),
        index: cmd.index,
        source: Some(cmd.raw.clone()),
    };
    out.raw = format_command(&out);
    out
}

/// Feed streamed text; get complete, validated commands back immediately.
pub struct LineParser<'a> {
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub space: Space,
    pub elements: Option<&'a ElementTable>,
    pub buffer: String,
    pub count: usize,
    pub in_fence: bool,
    pub prose: Vec<String>,
}

impl<'a> LineParser<'a> {
    pub fn new(
        width: Option<i64>,
        height: Option<i64>,
        space: Space,
        elements: Option<&'a ElementTable>,
    ) -> Self {
        assert!(
            space == Space::Pixels || (width.is_some() && height.is_some()),
            "norm1000 needs the frame size"
        );
        LineParser {
            width,
            height,
            space,
            elements,
            buffer: String::new(),
            count: 0,
            in_fence: false,
            prose: Vec::new(),
        }
    }

    pub fn feed(&mut self, chunk: &str) -> Vec<Parsed> {
        self.buffer.push_str(chunk);
        let mut out = Vec::new();
        while let Some(i) = self.buffer.find('\n') {
            let line: String = self.buffer[..i].to_string();
            self.buffer.drain(..=i);
            out.extend(self.line(&line));
        }
        out
    }

    pub fn flush(&mut self) -> Vec<Parsed> {
        let line = std::mem::take(&mut self.buffer);
        if line.trim().is_empty() {
            Vec::new()
        } else {
            self.line(&line)
        }
    }

    fn line(&mut self, line: &str) -> Vec<Parsed> {
        let stripped = line.trim();
        let mut line = line.to_string();
        if stripped.starts_with("```") {
            self.in_fence = !self.in_fence;
            let rest = stripped.trim_start_matches('`').trim();
            let tag = !rest.is_empty()
                && rest
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                && !VERBS.contains(&rest.to_lowercase().as_str());
            if rest.is_empty() || tag {
                return Vec::new();
            }
            line = rest.to_string();
        }
        let p = match self.space {
            Space::Norm1000 => {
                let ctx = Ctx {
                    width: Some(GRID + 1),
                    height: Some(GRID + 1),
                    index: self.count,
                    elements: self.elements,
                };
                match parse_line(&line, &ctx) {
                    Some(Parsed::Cmd(c)) => Some(Parsed::Cmd(grid_to_frame(
                        c,
                        self.width.unwrap(),
                        self.height.unwrap(),
                    ))),
                    other => other,
                }
            }
            Space::Pixels => {
                let ctx = Ctx {
                    width: self.width,
                    height: self.height,
                    index: self.count,
                    elements: self.elements,
                };
                parse_line(&line, &ctx)
            }
        };
        match p {
            None => {
                if !stripped.is_empty() {
                    self.prose.push(stripped.to_string());
                }
                Vec::new()
            }
            Some(p) => {
                self.count += 1;
                vec![p]
            }
        }
    }
}

pub fn parse_all(
    text: &str,
    width: Option<i64>,
    height: Option<i64>,
    space: Space,
    elements: Option<&ElementTable>,
) -> Vec<Parsed> {
    let mut p = LineParser::new(width, height, space, elements);
    let mut out = p.feed(text);
    out.extend(p.flush());
    out
}

/// True when the held key is a modifier (for the held-state summary).
pub fn holds_modifier(cmd: &Command) -> bool {
    matches!(&cmd.verb, Verb::Hold(HoldKey::Key(k)) if is_modifier(k))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(line: &str) -> Option<Parsed> {
        parse_line(
            line,
            &Ctx {
                width: Some(1000),
                height: Some(800),
                index: 0,
                elements: None,
            },
        )
    }
    fn cmd(line: &str) -> Command {
        match one(line) {
            Some(Parsed::Cmd(c)) => c,
            other => panic!("{line:?} -> {other:?}"),
        }
    }
    fn rejected(line: &str) -> String {
        match one(line) {
            Some(Parsed::Bad(r)) => r.reason,
            other => panic!("{line:?} -> {other:?}"),
        }
    }

    #[test]
    fn basic_verbs() {
        assert_eq!(
            cmd("click 10 20").verb,
            Verb::Click {
                x: 10,
                y: 20,
                button: Button::Left,
                count: 1
            }
        );
        assert_eq!(
            cmd("click 10 20 right x2").verb,
            Verb::Click {
                x: 10,
                y: 20,
                button: Button::Right,
                count: 2
            }
        );
        assert_eq!(
            cmd("rightclick 1 2").verb,
            Verb::Click {
                x: 1,
                y: 2,
                button: Button::Right,
                count: 1
            }
        );
        assert_eq!(cmd("double 5 5").verb, Verb::Double { x: 5, y: 5 });
        assert_eq!(
            cmd("drag 1 2 3 4").verb,
            Verb::Drag {
                x1: 1,
                y1: 2,
                x2: 3,
                y2: 4
            }
        );
        assert_eq!(
            cmd("scroll 500 400 0 300").verb,
            Verb::Scroll {
                x: 500,
                y: 400,
                dx: 0,
                dy: 300
            }
        );
        assert_eq!(
            cmd("type \"hi\\nthere\"").verb,
            Verb::Type {
                text: "hi\nthere".into()
            }
        );
        assert_eq!(
            cmd("press ctrl+shift+t").verb,
            Verb::Press {
                keys: vec!["control".into(), "shift".into(), "t".into()]
            }
        );
        assert_eq!(
            cmd("press return").verb,
            Verb::Press {
                keys: vec!["return".into()]
            }
        );
        assert_eq!(
            cmd("hold shift").verb,
            Verb::Hold(HoldKey::Key("shift".into()))
        );
        assert_eq!(
            cmd("hold mouse").verb,
            Verb::Hold(HoldKey::Mouse(Button::Left))
        );
        assert_eq!(cmd("release all").verb, Verb::Release(HoldKey::All));
        assert_eq!(cmd("wait 500").verb, Verb::Wait { ms: 500 });
        assert_eq!(cmd("say \"ok\"").verb, Verb::Say { text: "ok".into() });
        assert_eq!(
            cmd("done \"finished\"").verb,
            Verb::Done {
                text: "finished".into()
            }
        );
        assert_eq!(
            cmd("open \"Notepad\"").verb,
            Verb::Open {
                text: "Notepad".into()
            }
        );
        assert_eq!(
            cmd("task add \"buy milk\"").verb,
            Verb::Task(TaskOp::Add("buy milk".into()))
        );
        assert_eq!(cmd("task done 3").verb, Verb::Task(TaskOp::Done(3)));
        assert_eq!(
            cmd("inspect 0 0 100 100").verb,
            Verb::Inspect {
                x: 0,
                y: 0,
                w: 100,
                h: 100
            }
        );
        assert_eq!(
            cmd("point 10 20 \"Here\"").verb,
            Verb::PointAt {
                x: 10,
                y: 20,
                label: "Here".into()
            }
        );
        assert_eq!(
            cmd("ink circle 10 10 5").verb,
            Verb::Circle { x: 10, y: 10, r: 5 }
        );
        assert_eq!(cmd("clear").verb, Verb::Clear);
    }

    #[test]
    fn lenient_forms() {
        assert_eq!(
            cmd("- click(10, 20)").verb,
            Verb::Click {
                x: 10,
                y: 20,
                button: Button::Left,
                count: 1
            }
        );
        assert_eq!(cmd("1. click 10,20").raw, "click 10,20");
        assert_eq!(
            cmd("`press enter`").verb,
            Verb::Press {
                keys: vec!["return".into()]
            }
        );
        assert_eq!(
            cmd("type \u{201c}smart\u{201d}").verb,
            Verb::Type {
                text: "smart".into()
            }
        );
        assert_eq!(
            cmd("click 10.5 20.5").verb,
            Verb::Click {
                x: 10,
                y: 20,
                button: Button::Left,
                count: 1
            }
        );
        assert_eq!(
            cmd("hotkey ctrl+l").verb,
            Verb::Press {
                keys: vec!["control".into(), "l".into()]
            }
        );
    }

    #[test]
    fn prose_and_rejections() {
        assert_eq!(one("Move the mouse to the button"), None);
        assert_eq!(one("Type the query into the box"), None);
        assert_eq!(one("I will now click the button"), None);
        assert_eq!(one("click10 20"), None);
        assert_eq!(one("# comment"), None);
        assert_eq!(
            rejected("click 2000 10"),
            "point 2000,10 outside screenshot"
        );
        assert_eq!(rejected("press hyperkey"), "unknown key in 'hyperkey'");
        assert_eq!(rejected("wait 20000"), "wait must be 0-10000 ms");
        assert_eq!(rejected("type \"open"), "unterminated quoted string");
        assert_eq!(
            rejected("click 10 20 sideways"),
            "unknown click option 'sideways'"
        );
        assert_eq!(
            rejected("press #3"),
            "no element table this turn; use coordinates"
        );
        assert_eq!(rejected("drag 1 2"), "drag needs X1 Y1 X2 Y2");
    }

    #[test]
    fn element_lines() {
        let t = ElementTable::build(
            "t".into(),
            1000,
            800,
            vec![
                Element {
                    role: "button".into(),
                    title: Some("Send".into()),
                    enabled: true,
                    x: 10,
                    y: 10,
                    w: 40,
                    h: 20,
                    ..Default::default()
                },
                Element {
                    role: "field".into(),
                    title: Some("To".into()),
                    enabled: true,
                    x: 10,
                    y: 50,
                    w: 200,
                    h: 20,
                    ..Default::default()
                },
                Element {
                    role: "button".into(),
                    title: Some("Off".into()),
                    enabled: false,
                    x: 10,
                    y: 90,
                    w: 40,
                    h: 20,
                    ..Default::default()
                },
            ],
        );
        let ctx = Ctx {
            width: Some(1000),
            height: Some(800),
            index: 0,
            elements: Some(&t),
        };
        let Some(Parsed::Cmd(c)) = parse_line("click #1", &ctx) else {
            panic!()
        };
        assert_eq!(c.raw, "press #1");
        assert_eq!(describe(&c), "press #1 (button \"Send\")");
        let Some(Parsed::Cmd(c)) = parse_line("type #2 \"bob\"", &ctx) else {
            panic!()
        };
        assert!(matches!(c.verb, Verb::ElType { n: 2, .. }));
        let Some(Parsed::Bad(r)) = parse_line("press #3", &ctx) else {
            panic!()
        };
        assert_eq!(r.reason, "element #3 is disabled");
        let Some(Parsed::Bad(r)) = parse_line("press #9", &ctx) else {
            panic!()
        };
        assert_eq!(r.reason, "no element #9 in the table");
        let Some(Parsed::Cmd(c)) = parse_line("point #1", &ctx) else {
            panic!()
        };
        assert!(matches!(c.verb, Verb::ElPoint { ref label, .. } if label == "Send"));
    }

    #[test]
    fn streaming_parser_and_fences() {
        let mut p = LineParser::new(Some(1000), Some(800), Space::Pixels, None);
        assert!(p.feed("cli").is_empty());
        let out = p.feed("ck 1 2\n```text\nsay \"x\"\nSome prose here\n```\ndone \"ok\"");
        assert_eq!(out.len(), 2);
        let rest = p.flush();
        assert_eq!(rest.len(), 1);
        assert_eq!(p.prose, vec!["Some prose here"]);
    }

    #[test]
    fn grid_conversion() {
        let out = parse_all(
            "click 500 500\nscroll 0 999 0 300\ncircle 500 500 100\n",
            Some(1920),
            Some(1080),
            Space::Norm1000,
            None,
        );
        let Parsed::Cmd(c) = &out[0] else { panic!() };
        assert_eq!(
            c.verb,
            Verb::Click {
                x: 960,
                y: 540,
                button: Button::Left,
                count: 1
            }
        );
        assert_eq!(c.raw, "click 960 540 left");
        assert_eq!(c.source.as_deref(), Some("click 500 500"));
        let Parsed::Cmd(c) = &out[1] else { panic!() };
        assert_eq!(
            c.verb,
            Verb::Scroll {
                x: 0,
                y: 1078,
                dx: 0,
                dy: 300
            }
        );
        let Parsed::Cmd(c) = &out[2] else { panic!() };
        assert_eq!(
            c.verb,
            Verb::Circle {
                x: 960,
                y: 540,
                r: 150
            }
        );
        // 1000 is valid on the grid (inclusive), clamped to the last pixel.
        let out = parse_all(
            "click 1000 1000",
            Some(100),
            Some(50),
            Space::Norm1000,
            None,
        );
        let Parsed::Cmd(c) = &out[0] else { panic!() };
        assert_eq!(
            c.verb,
            Verb::Click {
                x: 99,
                y: 49,
                button: Button::Left,
                count: 1
            }
        );
    }

    #[test]
    fn quoting_round_trip() {
        let s = "a \"b\" \\ c\nd";
        assert_eq!(unquote(&quote(s)), s);
        assert_eq!(round_half_even(2.5), 2);
        assert_eq!(round_half_even(3.5), 4);
        assert_eq!(round_half_even(-2.5), -2);
    }
}
