//! The look of OpenDive's own windows: a monochrome palette (black, white and
//! greys) set in Geist, light or dark to match Windows, sized for the
//! screen's DPI. Only data and arithmetic live here, so it is tested on every
//! platform; the GDI drawing is in `win::paint` and `win::ui`.

/// A colour as red, green, blue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    /// As a Win32 COLORREF (0x00BBGGRR).
    pub const fn colorref(self) -> u32 {
        ((self.2 as u32) << 16) | ((self.1 as u32) << 8) | self.0 as u32
    }
}

/// The colours of one theme.
#[derive(Debug)]
pub struct Palette {
    /// Behind everything (the edit field).
    pub background: Rgb,
    /// Main text and the primary button.
    pub foreground: Rgb,
    /// Panels: the dialog, the status pill.
    pub card: Rgb,
    /// A quiet fill (a pressed secondary button).
    pub muted: Rgb,
    /// Secondary text.
    pub muted_foreground: Rgb,
    /// 1px hairlines.
    pub border: Rgb,
    /// A slightly stronger hairline (fields, the pill over any screen).
    pub input: Rgb,
    /// Where OpenDive points on screen, and the "working" dot.
    pub accent: Rgb,
    /// The outline around overlay strokes so they read on any background.
    pub halo: Rgb,
    /// The "listening" dot, and its soft ring.
    pub recording: Rgb,
    pub recording_soft: Rgb,
}

pub static LIGHT: Palette = Palette {
    background: Rgb(0xff, 0xff, 0xff),
    foreground: Rgb(0x11, 0x11, 0x11),
    card: Rgb(0xff, 0xff, 0xff),
    muted: Rgb(0xf4, 0xf4, 0xf5),
    muted_foreground: Rgb(0x63, 0x63, 0x6b),
    border: Rgb(0xec, 0xec, 0xee),
    input: Rgb(0xd9, 0xd9, 0xde),
    accent: Rgb(0x25, 0x63, 0xeb),
    halo: Rgb(0xff, 0xff, 0xff),
    recording: Rgb(0xdc, 0x26, 0x26),
    recording_soft: Rgb(0xfe, 0xca, 0xca),
};

pub static DARK: Palette = Palette {
    background: Rgb(0x09, 0x09, 0x0b),
    foreground: Rgb(0xf4, 0xf4, 0xf5),
    card: Rgb(0x12, 0x12, 0x16),
    muted: Rgb(0x1a, 0x1a, 0x1f),
    muted_foreground: Rgb(0x9a, 0x9a, 0xa0),
    border: Rgb(0x23, 0x23, 0x29),
    input: Rgb(0x38, 0x38, 0x3f),
    accent: Rgb(0x60, 0xa5, 0xfa),
    halo: Rgb(0x09, 0x09, 0x0b),
    recording: Rgb(0xf8, 0x71, 0x71),
    recording_soft: Rgb(0x5c, 0x1d, 0x1d),
};

pub fn palette(dark: bool) -> &'static Palette {
    if dark { &DARK } else { &LIGHT }
}

/// The colour the overlay keys out as transparent. No palette colour may equal it,
/// and neither may a notch colour: the notch is keyed the same way.
pub const COLOR_KEY: Rgb = Rgb(0xff, 0x00, 0xff);

/// Notch fill, text, placeholder and the spark. All distinct from [`COLOR_KEY`].
pub const NOTCH_FILL: Rgb = Rgb(0x2c, 0x2c, 0x2e);
pub const NOTCH_TEXT: Rgb = Rgb(0xff, 0xff, 0xff);
pub const NOTCH_PLACEHOLDER: Rgb = Rgb(0x8e, 0x8e, 0x93);
pub const NOTCH_ORANGE: Rgb = Rgb(0xff, 0x6b, 0x1a);

/// Command bar, listening pill, resting spark and the compact status pill,
/// in device-independent pixels.
pub const NOTCH_BAR_W: i32 = 460;
pub const NOTCH_BAR_H: i32 = 36;
pub const NOTCH_LISTEN_W: i32 = 132;
pub const NOTCH_LISTEN_H: i32 = 32;
pub const NOTCH_REST_W: i32 = 44;
pub const NOTCH_REST_H: i32 = 28;
pub const NOTCH_WORK_H: i32 = 32;
pub const NOTCH_WORK_MAX_W: i32 = 280;
// The working pill never outgrows the command bar.
const _: () = assert!(NOTCH_WORK_MAX_W < NOTCH_BAR_W);

/// `v` device-independent pixels at `dpi` (96 = 100%), rounded.
pub fn scale(v: i32, dpi: u32) -> i32 {
    let dpi = if dpi == 0 { 96 } else { dpi as i64 };
    let n = v as i64 * dpi;
    (if n >= 0 { (n + 48) / 96 } else { (n - 48) / 96 }) as i32
}

/// What OpenDive is doing. Listening wins over working.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Activity {
    #[default]
    Idle,
    Working,
    Listening,
}

impl Activity {
    pub fn of(listening: bool, working: bool) -> Self {
        if listening {
            Activity::Listening
        } else if working {
            Activity::Working
        } else {
            Activity::Idle
        }
    }
}

/// The notch's status line, or None when there is nothing to show.
pub fn status_line(status: &str, activity: Activity) -> Option<String> {
    if !status.is_empty() {
        return Some(status.to_string());
    }
    match activity {
        Activity::Listening => Some("Listening…".into()),
        Activity::Working => Some("Working…".into()),
        Activity::Idle => None,
    }
}

/// How long an idle status stays up before it fades: longer text, longer
/// time, within 6 to 20 seconds.
pub fn status_hold_ms(text: &str) -> u32 {
    (6000 + 60 * text.chars().count() as u32).min(20_000)
}

/// Which pill the notch draws. An open command bar wins, so a click or the
/// tray can always reveal it; otherwise listening, then a running or idle
/// status, then the resting spark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotchMode {
    Rest,
    Bar,
    Listen,
    Work,
}

pub fn notch_mode(expanded: bool, listening: bool, working: bool, has_status: bool) -> NotchMode {
    if expanded {
        NotchMode::Bar
    } else if listening {
        NotchMode::Listen
    } else if working || has_status {
        NotchMode::Work
    } else {
        NotchMode::Rest
    }
}

/// Short model name for the notch, from a `vendor:model` spec.
///
/// Drops the vendor and any `org/` prefix, splits on everything that is not
/// a letter or digit, skips tokens with no letter, and keeps two words,
/// capitalized. `openrouter:deepseek/deepseek-flash` is "Deepseek Flash".
pub fn model_label(spec: &str) -> String {
    let model = spec
        .split_once(':')
        .map(|(_, m)| m)
        .filter(|m| !m.is_empty())
        .unwrap_or(spec);
    let name = model.rsplit('/').next().unwrap_or(model);
    let mut words = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| w.chars().any(|c| c.is_ascii_alphabetic()));
    let Some(first) = words.next() else {
        return "Model".into();
    };
    match words.next() {
        Some(second) => format!("{} {}", capitalize(first), capitalize(second)),
        None => capitalize(first),
    }
}

fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase(),
        None => String::new(),
    }
}

/// The caption under the notch once a run has acted.
/// Under a second: "first action 340ms". Otherwise one decimal: "first action 1.1s".
pub fn first_action_label(ms: u128) -> String {
    if ms < 1000 {
        format!("first action {ms}ms")
    } else {
        format!("first action {:.1}s", ms as f64 / 1000.0)
    }
}

/// A line that counts as the run's first real action: an indented command
/// (`  ...`) or an `instant:` line. Refusals and failures do not count.
pub fn is_action_line(line: &str) -> bool {
    if !(line.starts_with("  ") || line.starts_with("instant:")) {
        return false;
    }
    let lower = line.to_ascii_lowercase();
    !lower.contains("refused") && !lower.contains("failed")
}

/// At most `max` characters, with an ellipsis when cut.
pub fn clip(text: &str, max: usize) -> String {
    let mut t: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        t.push('…');
    }
    t
}

/// Whether the bundled Geist has every character of `s`: Latin (with
/// Vietnamese), Cyrillic, common punctuation, currency and arrows. Text with
/// anything else (CJK, Indic, emoji…) is drawn in Segoe UI, whose system font
/// linking finds the glyphs.
pub fn geist_covers(s: &str) -> bool {
    s.chars().all(|c| {
        matches!(c as u32,
            0x09 | 0x0a | 0x0d
            | 0x20..=0x7e
            | 0xa0..=0xac
            | 0xae..=0x113
            | 0x116..=0x12b
            | 0x12e..=0x137
            | 0x139..=0x13e
            | 0x141..=0x148
            | 0x14a..=0x14d
            | 0x150..=0x17e
            | 0x300..=0x304
            | 0x306..=0x30c
            | 0x400..=0x45f
            | 0x1ea0..=0x1ef9
            | 0x2013..=0x2014
            | 0x2018..=0x201a
            | 0x201c..=0x201e
            | 0x2020..=0x2022
            | 0x2026
            | 0x2030
            | 0x2032..=0x2033
            | 0x2039..=0x203a
            | 0x20ac
            | 0x20b9
            | 0x2122
            | 0x2190..=0x2199
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colorref_is_bgr() {
        assert_eq!(Rgb(0x11, 0x22, 0x33).colorref(), 0x0033_2211);
        assert_eq!(COLOR_KEY.colorref(), 0x00ff_00ff);
    }

    #[test]
    fn palettes_match_the_design_and_never_hit_the_color_key() {
        assert_eq!(LIGHT.foreground, Rgb(0x11, 0x11, 0x11));
        assert_eq!(DARK.background, Rgb(0x09, 0x09, 0x0b));
        assert_eq!(LIGHT.border, Rgb(0xec, 0xec, 0xee));
        assert_eq!(DARK.border, Rgb(0x23, 0x23, 0x29));
        assert_eq!(LIGHT.muted_foreground, Rgb(0x63, 0x63, 0x6b));
        assert_eq!(DARK.muted_foreground, Rgb(0x9a, 0x9a, 0xa0));
        for p in [&LIGHT, &DARK] {
            for c in [
                p.background,
                p.foreground,
                p.card,
                p.muted,
                p.muted_foreground,
                p.border,
                p.input,
                p.accent,
                p.halo,
                p.recording,
                p.recording_soft,
            ] {
                assert_ne!(c, COLOR_KEY);
            }
        }
        assert!(std::ptr::eq(palette(true), &DARK));
        assert!(std::ptr::eq(palette(false), &LIGHT));
    }

    #[test]
    fn scale_rounds_by_dpi() {
        assert_eq!(scale(16, 96), 16);
        assert_eq!(scale(16, 144), 24);
        assert_eq!(scale(13, 120), 16); // 16.25
        assert_eq!(scale(10, 192), 20);
        assert_eq!(scale(16, 0), 16);
        assert_eq!(scale(-10, 144), -15);
    }

    #[test]
    fn status_line_and_activity() {
        assert_eq!(Activity::of(true, true), Activity::Listening);
        assert_eq!(Activity::of(false, true), Activity::Working);
        assert_eq!(Activity::of(false, false), Activity::Idle);
        assert_eq!(status_line("", Activity::Idle), None);
        assert_eq!(
            status_line("", Activity::Listening).as_deref(),
            Some("Listening…")
        );
        assert_eq!(
            status_line("", Activity::Working).as_deref(),
            Some("Working…")
        );
        assert_eq!(
            status_line("Done.", Activity::Listening).as_deref(),
            Some("Done.")
        );
    }

    #[test]
    fn status_hold_is_bounded() {
        assert_eq!(status_hold_ms(""), 6000);
        assert_eq!(status_hold_ms("abcde"), 6300);
        assert_eq!(status_hold_ms(&"x".repeat(500)), 20_000);
    }

    #[test]
    fn clip_adds_an_ellipsis_only_when_cut() {
        assert_eq!(clip("hello", 5), "hello");
        assert_eq!(clip("hello!", 5), "hello…");
        assert_eq!(clip("héllo wörld", 3), "hél…");
    }

    #[test]
    fn notch_colors_miss_the_color_key() {
        for c in [NOTCH_FILL, NOTCH_TEXT, NOTCH_PLACEHOLDER, NOTCH_ORANGE] {
            assert_ne!(c, COLOR_KEY);
        }
        assert_eq!(NOTCH_FILL, Rgb(0x2c, 0x2c, 0x2e));
        assert_eq!(NOTCH_ORANGE, Rgb(0xff, 0x6b, 0x1a));
        assert_eq!(NOTCH_PLACEHOLDER, Rgb(0x8e, 0x8e, 0x93));
    }

    #[test]
    fn notch_sizes_match_the_pills() {
        assert_eq!((NOTCH_BAR_W, NOTCH_BAR_H), (460, 36));
        assert_eq!((NOTCH_LISTEN_W, NOTCH_LISTEN_H), (132, 32));
        assert_eq!((NOTCH_REST_W, NOTCH_REST_H), (44, 28));
        assert_eq!(NOTCH_WORK_H, 32);
    }

    #[test]
    fn notch_mode_priority() {
        assert_eq!(notch_mode(true, true, true, true), NotchMode::Bar);
        assert_eq!(notch_mode(false, true, true, true), NotchMode::Listen);
        assert_eq!(notch_mode(false, false, true, false), NotchMode::Work);
        assert_eq!(notch_mode(false, false, false, true), NotchMode::Work);
        assert_eq!(notch_mode(false, false, false, false), NotchMode::Rest);
    }

    #[test]
    fn model_label_skips_vendor_org_and_numbers() {
        assert_eq!(
            model_label("openrouter:deepseek/deepseek-flash"),
            "Deepseek Flash"
        );
        assert_eq!(
            model_label("openrouter:google/gemini-3.1-flash-lite"),
            "Gemini Flash"
        );
        assert_eq!(model_label("anthropic:claude-haiku-5-5"), "Claude Haiku");
        assert_eq!(model_label("openai:gpt-6-luna"), "Gpt Luna");
        assert_eq!(model_label("fake:demo"), "Demo");
        assert_eq!(model_label("ollama:qwen3-vl:8b"), "Qwen3 Vl");
        assert_eq!(model_label(""), "Model");
    }

    #[test]
    fn first_action_label_picks_a_unit() {
        assert_eq!(first_action_label(0), "first action 0ms");
        assert_eq!(first_action_label(340), "first action 340ms");
        assert_eq!(first_action_label(999), "first action 999ms");
        assert_eq!(first_action_label(1000), "first action 1.0s");
        assert_eq!(first_action_label(1100), "first action 1.1s");
        assert_eq!(first_action_label(12_400), "first action 12.4s");
    }

    #[test]
    fn action_lines_ignore_refusals_and_failures() {
        assert!(is_action_line("  click the button"));
        assert!(is_action_line("  [dry run] click the button"));
        assert!(is_action_line("instant: click | type"));
        assert!(!is_action_line("  REFUSED click: guide mode"));
        assert!(!is_action_line("  failed click: no window"));
        assert!(!is_action_line("instant: REFUSED click"));
        assert!(!is_action_line("Stopping…"));
        assert!(!is_action_line("step_done p=0.20"));
        assert!(!is_action_line(" click"));
    }

    #[test]
    fn geist_coverage() {
        assert!(geist_covers("Open Notepad and type “hi” — 100 € … → done"));
        assert!(geist_covers("Café, Ångström, Łódź, tiếng Việt"));
        assert!(geist_covers("Привет"));
        assert!(!geist_covers("नमस्ते"));
        assert!(!geist_covers("తెలుగు"));
        assert!(!geist_covers("日本語"));
        assert!(!geist_covers("ok 👍"));
        assert!(!geist_covers("✓"));
    }
}
