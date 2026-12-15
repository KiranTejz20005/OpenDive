//! Instant commands: a small English grammar matched before any model call.
//!
//! ```text
//! open <app or folder>       -> open "<name>"
//! scroll up|down [N]         -> scroll X Y 0 DY   (N notches of 120 px, default 3)
//! next tab | previous tab    -> press control+tab | press control+shift+tab
//! zoom in | zoom out         -> press control+= | press control+-
//! press <key chord>          -> press <chord>
//! click | double click | right click   -> at the pointer
//! type <text>                -> type "<text>"
//! again | a little more      -> within 15 s of a scroll: the same scroll (half of it)
//! ```
//!
//! A match becomes ordinary command lines that run through the safety gate
//! and the mode exactly like model lines. No model, network or key needed.
//!, with Windows shortcuts.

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

fn clean(text: &str) -> String {
    static POLITE: OnceLock<Regex> = OnceLock::new();
    static PLEASE: OnceLock<Regex> = OnceLock::new();
    let s = text.trim().replace('\u{2019}', "'");
    let s = re(
        &POLITE,
        r"(?i)^(?:please\s+|(?:hey\s+)?open\s?dive[,\s]+|can you\s+|could you\s+)+",
    )
    .replace(&s, "")
    .to_string();
    let s = re(&PLEASE, r"(?i)\s+please$").replace(&s, "").to_string();
    s.trim_end_matches([' ', '.', '!']).trim().to_string()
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

/// The instant command `text` asks for, or None (send it to the model).
/// `last_scroll` is (time, dx, dy) of the last scroll in this session.
pub fn matches(text: &str, last_scroll: Option<(f64, i64, i64)>, now: f64) -> Option<Intent> {
    if text.trim().contains('\n') || text.chars().count() > MAX_TYPE_CHARS + 16 {
        return None;
    }
    let s = clean(text);
    if s.is_empty() {
        return None;
    }
    let low = s.to_lowercase();
    let (verb, rest) = s.split_once(' ').unwrap_or((&s, ""));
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
        return Some(Intent::Open(name));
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
        r"^(double[\s-]?click|right[\s-]?click|click)(?:\s+(?:here|there|it|that))?$",
    )
    .captures(&low)
    {
        let word: String = m[1].chars().filter(|c| *c != '-' && *c != ' ').collect();
        return Some(match word.as_str() {
            "doubleclick" => Intent::Click {
                right: false,
                count: 2,
            },
            "rightclick" => Intent::Click {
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
        matches(s, None, 0.0)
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
        assert_eq!(m("open a new tab"), None);
        assert_eq!(m("scroll down 99"), None);
        assert_eq!(m("find the cheapest flight"), None);
        assert_eq!(m("again"), None, "nothing to repeat");
    }

    #[test]
    fn repeat_and_plans() {
        let r = matches("a little more", Some((10.0, 0, 360)), 12.0).unwrap();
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
            matches("again", Some((10.0, 0, 360)), 30.0),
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
}
