//! The always-on-top status notch and the on-screen drawings.
//!
//! Two override-redirect windows, so the window manager never frames,
//! moves or focuses them: the notch at the top centre of the main monitor
//! (status text, listening and working states) and a drawing window for
//! where OpenDive points or acts. Both are input-transparent (an empty SHAPE
//! input region), so clicks fall through and the keyboard focus never moves.
//!
//! Everything is drawn in software into a pixel buffer (text in the bundled
//! Geist through fontdue) and sent with PutImage. The visible outline is cut
//! with the SHAPE bounding region, which gives the rounded notch and the
//! see-through drawing window with or without a compositor (the edges are
//! not anti-aliased against the desktop).
//!
//! The state lives behind a lock; any thread updates it and the overlay
//! thread redraws. Without a display the calls are harmless no-ops.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    self, AtomEnum, ClipOrdering, ConfigureWindowAux, ConnectionExt as _, CreateGCAux,
    CreateWindowAux, EventMask, ImageFormat, ImageOrder, PropMode, Rectangle, StackMode,
    VisualClass, WindowClass,
};
use x11rb::wrapper::ConnectionExt as _;

use crate::theme::{
    self, Activity, NOTCH_FILL, NOTCH_LISTEN_H, NOTCH_LISTEN_W, NOTCH_ORANGE, NOTCH_PLACEHOLDER,
    NOTCH_REST_H, NOTCH_REST_W, NOTCH_TEXT, NOTCH_WORK_H, NOTCH_WORK_MAX_W, NotchMode, Rgb, scale,
};

/// A drawing on the overlay, in screen pixels (the same shapes as Windows).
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
struct State {
    shapes: Vec<Shape>,
    status: String,
    status_at: Option<Instant>,
    listening: bool,
    working: bool,
    first_action: Option<String>,
    provider: String,
    /// Bumped when the drawings change.
    shapes_rev: u64,
    /// Something changed since the last draw.
    dirty: bool,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
static WAKE: Condvar = Condvar::new();
static QUIT: AtomicBool = AtomicBool::new(false);
/// True while the overlay windows exist.
pub static SHOWN: AtomicBool = AtomicBool::new(false);
static THREAD: OnceLock<Mutex<Option<std::thread::JoinHandle<()>>>> = OnceLock::new();

fn with_state(f: impl FnOnce(&mut State)) {
    if let Ok(mut g) = STATE.lock() {
        let s = g.get_or_insert_with(State::default);
        f(s);
        s.dirty = true;
    }
    WAKE.notify_all();
}

pub fn overlay_add(s: Shape) {
    with_state(|o| {
        o.shapes.push(s);
        if o.shapes.len() > 24 {
            o.shapes.remove(0);
        }
        o.shapes_rev += 1;
    });
}

pub fn overlay_clear() {
    with_state(|o| {
        if !o.shapes.is_empty() {
            o.shapes.clear();
            o.shapes_rev += 1;
        }
    });
}

/// Status text for the notch; while idle it fades after a few seconds.
pub fn overlay_status(text: &str) {
    let t = theme::clip(text, 140);
    with_state(|o| {
        o.status = t;
        o.status_at = Some(Instant::now());
    });
}

/// The listening pill. Turning it on clears the old status line.
pub fn overlay_listening(on: bool) {
    with_state(|o| {
        if on && !o.listening {
            o.status.clear();
        }
        o.listening = on;
    });
}

/// The notch shows a working line while a request runs.
pub fn overlay_working(on: bool) {
    with_state(|o| o.working = on);
}

/// The caption "first action 340ms" once a run has acted; None clears it.
pub fn set_first_action(label: Option<&str>) {
    with_state(|o| o.first_action = label.map(str::to_string));
}

/// The model the notch names when it rests.
pub fn set_provider(spec: &str) {
    let l = theme::model_label(spec);
    with_state(|o| o.provider = l);
}

/// Light or dark drawings: dark unless `OPENDIVE_THEME` or `GTK_THEME` says light.
pub fn want_dark(opendive_theme: Option<&str>, gtk_theme: Option<&str>) -> bool {
    match opendive_theme
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("light") => return false,
        Some("dark") => return true,
        _ => {}
    }
    match gtk_theme.map(|s| s.to_ascii_lowercase()) {
        Some(t) if t.ends_with(":light") => false,
        Some(t) if t.contains("dark") => true,
        _ => true,
    }
}

/// `Xft.dpi` from the X resource database text, if set.
pub fn parse_xft_dpi(resources: &str) -> Option<u32> {
    resources.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        if k.trim() != "Xft.dpi" {
            return None;
        }
        let v: f64 = v.trim().parse().ok()?;
        (48.0..=480.0).contains(&v).then(|| v.round() as u32)
    })
}

// ---- Layout ----

/// A screen rectangle: x, y, width, height.
pub type Rect = (i32, i32, i32, i32);

/// Room for the dot and margins either side of the notch text.
pub fn notch_text_pad(dpi: u32) -> i32 {
    scale(40, dpi)
}

/// Where the notch goes on monitor `mon` for `mode`, given how wide its
/// text is: centred at the top, the working pill as wide as its text
/// within the theme's limits.
pub fn notch_layout(mode: NotchMode, mon: Rect, dpi: u32, text_w: i32) -> Rect {
    let (w, h) = match mode {
        NotchMode::Rest => (scale(NOTCH_REST_W, dpi), scale(NOTCH_REST_H, dpi)),
        NotchMode::Listen => (scale(NOTCH_LISTEN_W, dpi), scale(NOTCH_LISTEN_H, dpi)),
        NotchMode::Work | NotchMode::Bar => {
            let min = scale(NOTCH_LISTEN_W, dpi);
            let max = scale(NOTCH_WORK_MAX_W, dpi).min(mon.2.max(min));
            (
                (text_w + notch_text_pad(dpi)).clamp(min, max),
                scale(NOTCH_WORK_H, dpi),
            )
        }
    };
    (mon.0 + (mon.2 - w) / 2, mon.1 + scale(6, dpi), w, h)
}

/// `text` cut with an ellipsis so `measure` says it fits in `max` pixels.
pub fn fit_text(text: &str, max: i32, measure: impl Fn(&str) -> i32) -> String {
    if measure(text) <= max {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let t: String = chars[..mid].iter().collect::<String>() + "…";
        if measure(&t) <= max {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    chars[..lo]
        .iter()
        .collect::<String>()
        .trim_end()
        .to_string()
        + "…"
}

/// Whether an idle status line is still showing `elapsed_ms` after it was set.
pub fn status_visible(status: &str, elapsed_ms: u128, activity: Activity) -> bool {
    !status.is_empty()
        && (activity != Activity::Idle || elapsed_ms < theme::status_hold_ms(status) as u128)
}

// ---- Software drawing ----

/// A pixel buffer: 0 is see-through, anything else is 0xFF_RRGGBB.
pub struct Canvas {
    pub w: i32,
    pub h: i32,
    pub px: Vec<u32>,
}

fn rgb(c: Rgb) -> u32 {
    0xff00_0000 | (c.0 as u32) << 16 | (c.1 as u32) << 8 | c.2 as u32
}

fn mix(under: u32, over: u32, a: u32) -> u32 {
    if a >= 255 {
        return over;
    }
    let ch = |s: u32| {
        let u = (under >> s) & 0xff;
        let o = (over >> s) & 0xff;
        ((o * a + u * (255 - a) + 127) / 255) << s
    };
    0xff00_0000 | ch(16) | ch(8) | ch(0)
}

impl Canvas {
    pub fn new(w: i32, h: i32) -> Self {
        let (w, h) = (w.max(1), h.max(1));
        Canvas {
            w,
            h,
            px: vec![0; (w * h) as usize],
        }
    }

    /// Blend `c` at coverage `a` (0..255) over what is there. Over a
    /// see-through pixel the colour is either set or not, since the window
    /// shape is all or nothing.
    fn blend(&mut self, x: i32, y: i32, c: u32, a: u32) {
        if x < 0 || y < 0 || x >= self.w || y >= self.h || a == 0 {
            return;
        }
        let i = (y * self.w + x) as usize;
        let under = self.px[i];
        self.px[i] = if under == 0 {
            if a >= 128 { c } else { 0 }
        } else {
            mix(under, c, a)
        };
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, c: Rgb) {
        let c = rgb(c);
        for yy in y.max(0)..(y + h).min(self.h) {
            for xx in x.max(0)..(x + w).min(self.w) {
                self.px[(yy * self.w + xx) as usize] = c;
            }
        }
    }

    /// A rectangle with corners of radius `r`, anti-aliased inside.
    pub fn fill_round_rect(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32, c: Rgb) {
        let r = r.min(w / 2).min(h / 2).max(0);
        let col = rgb(c);
        let rf = r as f32;
        // The rectangle the corner circles are centred on, in continuous coordinates.
        let (ix0, iy0) = ((x + r) as f32, (y + r) as f32);
        let (ix1, iy1) = ((x + w - r) as f32, (y + h - r) as f32);
        for yy in y..y + h {
            for xx in x..x + w {
                let (px, py) = (xx as f32 + 0.5, yy as f32 + 0.5);
                let dx = (ix0 - px).max(px - ix1).max(0.0);
                let dy = (iy0 - py).max(py - iy1).max(0.0);
                let d = (dx * dx + dy * dy).sqrt();
                let cov = (rf - d + 0.5).clamp(0.0, 1.0);
                self.blend(xx, yy, col, (cov * 255.0) as u32);
            }
        }
    }

    pub fn fill_circle(&mut self, cx: i32, cy: i32, r: i32, c: Rgb) {
        self.ring(cx, cy, r, r + 1, c);
    }

    /// A ring of outer radius `r` and thickness `t` (a disc when t > r).
    pub fn ring(&mut self, cx: i32, cy: i32, r: i32, t: i32, c: Rgb) {
        let col = rgb(c);
        let inner = (r - t) as f32;
        for yy in cy - r - 1..=cy + r + 1 {
            for xx in cx - r - 1..=cx + r + 1 {
                let d = (((xx - cx) as f32).powi(2) + ((yy - cy) as f32).powi(2)).sqrt();
                let outer = (r as f32 + 0.5 - d).clamp(0.0, 1.0);
                let hole = if t > r {
                    0.0
                } else {
                    (inner + 0.5 - d).clamp(0.0, 1.0)
                };
                self.blend(xx, yy, col, ((outer - hole).max(0.0) * 255.0) as u32);
            }
        }
    }

    pub fn outline(&mut self, x: i32, y: i32, w: i32, h: i32, t: i32, c: Rgb) {
        self.fill_rect(x, y, w, t, c);
        self.fill_rect(x, y + h - t, w, t, c);
        self.fill_rect(x, y, t, h, c);
        self.fill_rect(x + w - t, y, t, h, c);
    }

    /// A line `t` pixels thick with round ends.
    pub fn line(&mut self, x1: i32, y1: i32, x2: i32, y2: i32, t: i32, c: Rgb) {
        let col = rgb(c);
        let half = t as f32 / 2.0;
        let (ax, ay, bx, by) = (x1 as f32, y1 as f32, x2 as f32, y2 as f32);
        let (dx, dy) = (bx - ax, by - ay);
        let len2 = (dx * dx + dy * dy).max(1e-6);
        let pad = t + 1;
        for yy in y1.min(y2) - pad..=y1.max(y2) + pad {
            for xx in x1.min(x2) - pad..=x1.max(x2) + pad {
                let (px, py) = (xx as f32, yy as f32);
                let k = (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0);
                let (qx, qy) = (ax + k * dx - px, ay + k * dy - py);
                let d = (qx * qx + qy * qy).sqrt();
                let cov = (half + 0.5 - d).clamp(0.0, 1.0);
                self.blend(xx, yy, col, (cov * 255.0) as u32);
            }
        }
    }

    /// The opaque area as rectangles: runs of each row, with identical
    /// neighbouring rows merged.
    pub fn mask_rects(&self) -> Vec<Rectangle> {
        let mut out: Vec<Rectangle> = Vec::new();
        let mut prev: Vec<(i32, i32)> = Vec::new();
        let mut open: Vec<usize> = Vec::new(); // indexes into out for prev's runs
        for y in 0..self.h {
            let row = &self.px[(y * self.w) as usize..((y + 1) * self.w) as usize];
            let mut runs = Vec::new();
            let mut x = 0;
            while x < self.w {
                if row[x as usize] != 0 {
                    let s = x;
                    while x < self.w && row[x as usize] != 0 {
                        x += 1;
                    }
                    runs.push((s, x - s));
                } else {
                    x += 1;
                }
            }
            if runs == prev {
                for &i in &open {
                    out[i].height += 1;
                }
            } else {
                open.clear();
                for &(s, w) in &runs {
                    open.push(out.len());
                    out.push(Rectangle {
                        x: s as i16,
                        y: y as i16,
                        width: w as u16,
                        height: 1,
                    });
                }
                prev = runs;
            }
        }
        out
    }

    /// The pixels as a 32 bits-per-pixel ZPixmap in the server's byte order.
    pub fn image_bytes(&self, msb_first: bool) -> Vec<u8> {
        let mut b = Vec::with_capacity(self.px.len() * 4);
        for &p in &self.px {
            let v = p & 0x00ff_ffff;
            b.extend_from_slice(&if msb_first {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            });
        }
        b
    }
}

/// Geist, rasterized and cached per character and size.
pub struct Text {
    font: fontdue::Font,
    cache: HashMap<(char, u32), (fontdue::Metrics, Vec<u8>)>,
}

static GEIST: &[u8] = include_bytes!("../../assets/fonts/Geist-Regular.ttf");

impl Text {
    pub fn new() -> Result<Self, String> {
        let font = fontdue::Font::from_bytes(GEIST, fontdue::FontSettings::default())
            .map_err(|e| e.to_string())?;
        Ok(Text {
            font,
            cache: HashMap::new(),
        })
    }

    pub fn width(&self, text: &str, px: f32) -> i32 {
        text.chars()
            .map(|c| self.font.metrics(c, px).advance_width)
            .sum::<f32>()
            .ceil() as i32
    }

    /// Ascent and descent at `px`, for centring a line.
    pub fn line(&self, px: f32) -> (i32, i32) {
        self.font
            .horizontal_line_metrics(px)
            .map(|m| (m.ascent.round() as i32, (-m.descent).round() as i32))
            .unwrap_or(((px * 0.8) as i32, (px * 0.2) as i32))
    }

    /// Draw `text` with its baseline at `y`.
    pub fn draw(&mut self, cv: &mut Canvas, x: i32, y: i32, text: &str, px: f32, c: Rgb) {
        let col = rgb(c);
        let mut pen = x as f32;
        for ch in text.chars() {
            let key = (ch, px.to_bits());
            let font = &self.font;
            let (m, bmp) = self
                .cache
                .entry(key)
                .or_insert_with(|| font.rasterize(ch, px));
            let gx = pen.round() as i32 + m.xmin;
            let gy = y - m.height as i32 - m.ymin;
            for row in 0..m.height {
                for col_i in 0..m.width {
                    let a = bmp[row * m.width + col_i] as u32;
                    cv.blend(gx + col_i as i32, gy + row as i32, col, a);
                }
            }
            pen += m.advance_width;
        }
    }
}

// ---- What to draw ----

/// The notch, drawn into a canvas of its size.
fn draw_notch(
    text: &mut Text,
    mode: NotchMode,
    size: (i32, i32),
    line: &str,
    working: bool,
    phase: f32,
    dpi: u32,
) -> Canvas {
    let (w, h) = size;
    let mut cv = Canvas::new(w, h);
    cv.fill_round_rect(0, 0, w, h, h / 2, NOTCH_FILL);
    let px = scale(13, dpi) as f32;
    let (asc, desc) = text.line(px);
    let base = (h + asc - desc) / 2;
    let dot_x = scale(16, dpi);
    match mode {
        NotchMode::Rest => {
            cv.fill_circle(w / 2, h / 2, scale(4, dpi), NOTCH_ORANGE);
        }
        NotchMode::Listen => {
            let p = theme::palette(true);
            let pulse = scale(3, dpi) as f32 * (0.5 + 0.5 * (phase * std::f32::consts::TAU).sin());
            cv.fill_circle(dot_x, h / 2, scale(5, dpi) + pulse as i32, p.recording_soft);
            cv.fill_circle(dot_x, h / 2, scale(4, dpi), p.recording);
            text.draw(&mut cv, scale(30, dpi), base, line, px, NOTCH_TEXT);
        }
        NotchMode::Work | NotchMode::Bar => {
            let dot = if working {
                NOTCH_ORANGE
            } else {
                NOTCH_PLACEHOLDER
            };
            cv.fill_circle(dot_x, h / 2, scale(4, dpi), dot);
            let max = w - notch_text_pad(dpi);
            let shown = fit_text(line, max, |t| text.width(t, px));
            text.draw(&mut cv, scale(28, dpi), base, &shown, px, NOTCH_TEXT);
        }
    }
    cv
}

/// The screen area a shape covers, labels and outlines included.
fn shape_bounds(s: &Shape, label_w: i32, dpi: u32) -> Rect {
    let m = scale(6, dpi);
    let lh = scale(22, dpi);
    match s {
        Shape::Dot { x, y, .. } => {
            let r = scale(10, dpi);
            let w = if label_w > 0 {
                r * 2 + label_w + m * 3
            } else {
                r * 2
            };
            (
                x - r - m,
                y - r.max(lh / 2) - m,
                w + m * 2,
                r.max(lh / 2) * 2 + m * 2,
            )
        }
        Shape::Circle { x, y, r } => (x - r - m, y - r - m, (r + m) * 2, (r + m) * 2),
        Shape::Rect { x, y, w, h, .. } => {
            let top = if label_w > 0 { lh + m } else { 0 };
            (
                x - m,
                y - m - top,
                (*w).max(label_w + m * 2) + m * 2,
                h + m * 2 + top,
            )
        }
        Shape::Arrow { x1, y1, x2, y2 } => {
            let p = scale(16, dpi);
            (
                x1.min(x2) - p,
                y1.min(y2) - p,
                (x1 - x2).abs() + p * 2,
                (y1 - y2).abs() + p * 2,
            )
        }
    }
}

fn union(a: Rect, b: Rect) -> Rect {
    let x0 = a.0.min(b.0);
    let y0 = a.1.min(b.1);
    let x1 = (a.0 + a.2).max(b.0 + b.2);
    let y1 = (a.1 + a.3).max(b.1 + b.3);
    (x0, y0, x1 - x0, y1 - y0)
}

/// Clip `r` to `area`; None when nothing is left.
pub fn clip_rect(r: Rect, area: Rect) -> Option<Rect> {
    let x0 = r.0.max(area.0);
    let y0 = r.1.max(area.1);
    let x1 = (r.0 + r.2).min(area.0 + area.2);
    let y1 = (r.1 + r.3).min(area.1 + area.3);
    (x1 > x0 && y1 > y0).then_some((x0, y0, x1 - x0, y1 - y0))
}

/// The drawings over `screen`: the window rectangle and its pixels.
fn draw_shapes(
    text: &mut Text,
    shapes: &[Shape],
    screen: Rect,
    dpi: u32,
    dark: bool,
) -> Option<(Rect, Canvas)> {
    let p = theme::palette(dark);
    let px = scale(12, dpi) as f32;
    let label = |s: &Shape| match s {
        Shape::Dot { label, .. } | Shape::Rect { label, .. } => theme::clip(label, 60),
        _ => String::new(),
    };
    let bounds = shapes
        .iter()
        .map(|s| {
            let l = label(s);
            let lw = if l.is_empty() { 0 } else { text.width(&l, px) };
            shape_bounds(s, lw, dpi)
        })
        .reduce(union)?;
    let area = clip_rect(bounds, screen)?;
    let (ox, oy) = (area.0, area.1);
    let mut cv = Canvas::new(area.2, area.3);
    let t = scale(3, dpi).max(2);
    let halo = t + 2;
    let (asc, desc) = text.line(px);
    let lh = scale(22, dpi);
    let m = scale(6, dpi);
    let tag = |cv: &mut Canvas, text: &mut Text, x: i32, y: i32, l: &str| {
        let w = text.width(l, px) + m * 2;
        cv.fill_round_rect(x, y, w, lh, scale(6, dpi), p.accent);
        text.draw(
            cv,
            x + m,
            y + (lh + asc - desc) / 2,
            l,
            px,
            Rgb(0xff, 0xff, 0xff),
        );
    };
    for s in shapes {
        match s {
            Shape::Dot { x, y, label: _ } => {
                let (x, y) = (x - ox, y - oy);
                cv.fill_circle(x, y, scale(9, dpi), p.halo);
                cv.fill_circle(x, y, scale(7, dpi), p.accent);
                let l = label(s);
                if !l.is_empty() {
                    tag(&mut cv, text, x + scale(10, dpi) + m, y - lh / 2, &l);
                }
            }
            Shape::Circle { x, y, r } => {
                let (x, y) = (x - ox, y - oy);
                cv.ring(x, y, r + 1, halo, p.halo);
                cv.ring(x, y, *r, t, p.accent);
            }
            Shape::Rect { x, y, w, h, .. } => {
                let (x, y) = (x - ox, y - oy);
                cv.outline(x - 1, y - 1, w + 2, h + 2, halo, p.halo);
                cv.outline(x, y, *w, *h, t, p.accent);
                let l = label(s);
                if !l.is_empty() {
                    tag(&mut cv, text, x, y - lh - scale(4, dpi), &l);
                }
            }
            Shape::Arrow { x1, y1, x2, y2 } => {
                let (x1, y1, x2, y2) = (x1 - ox, y1 - oy, x2 - ox, y2 - oy);
                let ang = ((y2 - y1) as f32).atan2((x2 - x1) as f32);
                let head = scale(14, dpi) as f32;
                let wing = |a: f32| {
                    (
                        x2 - (head * (ang + a).cos()) as i32,
                        y2 - (head * (ang + a).sin()) as i32,
                    )
                };
                let (l, r) = (wing(0.5), wing(-0.5));
                for (thick, c) in [(halo + 2, p.halo), (t, p.accent)] {
                    cv.line(x1, y1, x2, y2, thick, c);
                    cv.line(x2, y2, l.0, l.1, thick, c);
                    cv.line(x2, y2, r.0, r.1, thick, c);
                }
            }
        }
    }
    Some((area, cv))
}

// ---- X11 ----

struct Win {
    id: xproto::Window,
    at: Option<Rect>,
    mapped: bool,
}

struct X {
    conn: x11rb::rust_connection::RustConnection,
    root: xproto::Window,
    depth: u8,
    visual: xproto::Visualid,
    gc: xproto::Gcontext,
    msb: bool,
    screen: Rect,
    monitor: Rect,
    dpi: u32,
}

impl X {
    fn open() -> Result<Self, String> {
        let (conn, n) = x11rb::connect(None).map_err(|e| format!("no X display: {e}"))?;
        if conn
            .extension_information(shape::X11_EXTENSION_NAME)
            .map_err(|e| e.to_string())?
            .is_none()
        {
            return Err("the X server has no SHAPE extension".into());
        }
        let setup = conn.setup();
        let scr = &setup.roots[n];
        let (root, depth, visual) = (scr.root, scr.root_depth, scr.root_visual);
        let bpp = setup
            .pixmap_formats
            .iter()
            .find(|f| f.depth == depth)
            .map(|f| f.bits_per_pixel);
        let vt = scr
            .allowed_depths
            .iter()
            .flat_map(|d| d.visuals.iter())
            .find(|v| v.visual_id == visual);
        let ok = bpp == Some(32)
            && matches!(vt, Some(v) if v.class == VisualClass::TRUE_COLOR
                && v.red_mask == 0xff0000 && v.green_mask == 0xff00 && v.blue_mask == 0xff);
        if !ok {
            return Err("the screen is not 24-bit colour".into());
        }
        let msb = setup.image_byte_order == ImageOrder::MSB_FIRST;
        let screen = (
            0,
            0,
            scr.width_in_pixels as i32,
            scr.height_in_pixels as i32,
        );
        let monitor = conn
            .randr_get_monitors(root, true)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| {
                let m = r
                    .monitors
                    .iter()
                    .find(|m| m.primary)
                    .or(r.monitors.first())?;
                Some((m.x as i32, m.y as i32, m.width as i32, m.height as i32))
            })
            .filter(|m| m.2 > 0 && m.3 > 0)
            .unwrap_or(screen);
        let dpi = conn
            .get_property(
                false,
                root,
                AtomEnum::RESOURCE_MANAGER,
                AtomEnum::STRING,
                0,
                1 << 16,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| parse_xft_dpi(&String::from_utf8_lossy(&r.value)))
            .unwrap_or(96);
        let gc = conn.generate_id().map_err(|e| e.to_string())?;
        conn.create_gc(gc, root, &CreateGCAux::new())
            .map_err(|e| e.to_string())?;
        Ok(X {
            conn,
            root,
            depth,
            visual,
            gc,
            msb,
            screen,
            monitor,
            dpi,
        })
    }

    fn window(&self, name: &[u8]) -> Result<Win, String> {
        let c = &self.conn;
        let id = c.generate_id().map_err(|e| e.to_string())?;
        c.create_window(
            self.depth,
            id,
            self.root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            self.visual,
            &CreateWindowAux::new()
                .override_redirect(1)
                .background_pixel(0)
                .event_mask(EventMask::EXPOSURE),
        )
        .map_err(|e| e.to_string())?;
        let _ = c.change_property8(
            PropMode::REPLACE,
            id,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            name,
        );
        let _ = c.change_property8(
            PropMode::REPLACE,
            id,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"opendive\0OpenDive\0",
        );
        // No input region: clicks fall through and focus never comes here.
        c.shape_rectangles(
            shape::SO::SET,
            shape::SK::INPUT,
            ClipOrdering::UNSORTED,
            id,
            0,
            0,
            &[],
        )
        .map_err(|e| e.to_string())?;
        Ok(Win {
            id,
            at: None,
            mapped: false,
        })
    }

    /// Put `cv` on `w` at `at`, shaped to its opaque pixels, above the rest.
    fn show(&self, w: &mut Win, at: Rect, cv: &Canvas) {
        let c = &self.conn;
        if w.at != Some(at) {
            let _ = c.configure_window(
                w.id,
                &ConfigureWindowAux::new()
                    .x(at.0)
                    .y(at.1)
                    .width(at.2.max(1) as u32)
                    .height(at.3.max(1) as u32),
            );
            w.at = Some(at);
        }
        let _ = c.shape_rectangles(
            shape::SO::SET,
            shape::SK::BOUNDING,
            ClipOrdering::UNSORTED,
            w.id,
            0,
            0,
            &cv.mask_rects(),
        );
        // Send in bands that fit one request.
        let bytes = cv.image_bytes(self.msb);
        let row = cv.w as usize * 4;
        let max = c.maximum_request_bytes().saturating_sub(64).max(row);
        let band = (max / row).max(1);
        for (i, chunk) in bytes.chunks(band * row).enumerate() {
            let _ = c.put_image(
                ImageFormat::Z_PIXMAP,
                w.id,
                self.gc,
                cv.w as u16,
                (chunk.len() / row) as u16,
                0,
                (i * band) as i16,
                0,
                self.depth,
                chunk,
            );
        }
        if !w.mapped {
            let _ = c.map_window(w.id);
            w.mapped = true;
        }
        let _ = c.configure_window(
            w.id,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        );
    }

    fn hide(&self, w: &mut Win) {
        if w.mapped {
            let _ = self.conn.unmap_window(w.id);
            w.mapped = false;
        }
    }
}

/// What the notch shows, decided from the state.
fn notch_view(s: &mut State) -> (NotchMode, String, bool) {
    let activity = Activity::of(s.listening, s.working);
    let age = s.status_at.map(|t| t.elapsed().as_millis()).unwrap_or(0);
    if !status_visible(&s.status, age, activity) && activity == Activity::Idle {
        s.status.clear();
    }
    let line = theme::status_line(&s.status, activity).unwrap_or_default();
    let mode = theme::notch_mode(false, s.listening, s.working, !s.status.is_empty());
    let line = match (mode, &s.first_action) {
        (NotchMode::Work, Some(fa)) if !s.working && !s.status.is_empty() => {
            format!("{line}  ·  {fa}")
        }
        _ => line,
    };
    (mode, line, s.working)
}

fn run(x: X) {
    let dark = want_dark(
        std::env::var("OPENDIVE_THEME").ok().as_deref(),
        std::env::var("GTK_THEME").ok().as_deref(),
    );
    let mut text = match Text::new() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("opendive: overlay font: {e}");
            return;
        }
    };
    let (Ok(mut notch), Ok(mut draw)) =
        (x.window(b"OpenDive notch"), x.window(b"OpenDive overlay"))
    else {
        eprintln!("opendive: could not create the overlay windows");
        return;
    };
    SHOWN.store(true, Ordering::SeqCst);
    let t0 = Instant::now();
    let mut last_notch: Option<(NotchMode, String, bool, i32)> = None;
    let mut last_raise = Instant::now();
    let mut first = true;
    let mut drawn_rev = 0u64;
    while !QUIT.load(Ordering::SeqCst) {
        let mut exposed = false;
        while let Ok(Some(ev)) = x.conn.poll_for_event() {
            if matches!(ev, Event::Expose(_)) {
                exposed = true;
            }
        }
        let (view, shapes) = {
            let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
            let s = g.get_or_insert_with(State::default);
            let v = notch_view(s);
            s.dirty = false;
            let changed = s.shapes_rev != drawn_rev || (exposed && !s.shapes.is_empty());
            drawn_rev = s.shapes_rev;
            (v, changed.then(|| s.shapes.clone()))
        };
        let (mode, line, working) = view;
        // Listening pulses: redraw it ten times a second.
        let phase_step = if mode == NotchMode::Listen {
            (t0.elapsed().as_millis() / 100) as i32
        } else {
            0
        };
        let key = (mode, line.clone(), working, phase_step);
        if first || exposed || last_notch.as_ref() != Some(&key) {
            let px = scale(13, x.dpi) as f32;
            let at = notch_layout(mode, x.monitor, x.dpi, text.width(&line, px));
            let phase = (t0.elapsed().as_millis() % 1000) as f32 / 1000.0;
            let cv = draw_notch(&mut text, mode, (at.2, at.3), &line, working, phase, x.dpi);
            if exposed {
                notch.at = None;
            }
            x.show(&mut notch, at, &cv);
            last_notch = Some(key);
        }
        if let Some(shapes) = shapes {
            match draw_shapes(&mut text, &shapes, x.screen, x.dpi, dark) {
                Some((at, cv)) => x.show(&mut draw, at, &cv),
                None => x.hide(&mut draw),
            }
            // Keep the notch on top of the drawings.
            if notch.mapped {
                let _ = x.conn.configure_window(
                    notch.id,
                    &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                );
            }
        }
        // Other override-redirect windows (menus, full-screen apps) may cover us.
        if last_raise.elapsed() > Duration::from_secs(2) {
            for w in [&draw, &notch] {
                if w.mapped {
                    let _ = x.conn.configure_window(
                        w.id,
                        &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                    );
                }
            }
            last_raise = Instant::now();
        }
        if x.conn.flush().is_err() {
            break;
        }
        first = false;
        let wait = if mode == NotchMode::Listen { 50 } else { 250 };
        let g = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if !g.as_ref().is_some_and(|s| s.dirty) && !QUIT.load(Ordering::SeqCst) {
            let _ = WAKE.wait_timeout(g, Duration::from_millis(wait));
        }
    }
    let _ = x.conn.destroy_window(notch.id);
    let _ = x.conn.destroy_window(draw.id);
    let _ = x.conn.flush();
    SHOWN.store(false, Ordering::SeqCst);
}

/// Open the overlay on its own thread. Errors when there is no usable display.
pub fn start() -> Result<(), String> {
    let x = X::open()?;
    QUIT.store(false, Ordering::SeqCst);
    let t = std::thread::Builder::new()
        .name("overlay".into())
        .spawn(move || run(x))
        .map_err(|e| e.to_string())?;
    let slot = THREAD.get_or_init(|| Mutex::new(None));
    if let Ok(mut g) = slot.lock() {
        *g = Some(t);
    }
    Ok(())
}

/// Close the overlay windows and wait for its thread.
pub fn quit() {
    QUIT.store(true, Ordering::SeqCst);
    WAKE.notify_all();
    if let Some(slot) = THREAD.get()
        && let Ok(mut g) = slot.lock()
        && let Some(t) = g.take()
    {
        let _ = t.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MON: Rect = (0, 0, 1920, 1080);

    #[test]
    fn notch_is_centred_at_the_top() {
        let r = notch_layout(NotchMode::Rest, MON, 96, 0);
        assert_eq!(r, (938, 6, 44, 28));
        let r = notch_layout(NotchMode::Listen, (1920, 0, 2560, 1440), 96, 0);
        assert_eq!(r.0, 1920 + (2560 - 132) / 2);
        assert_eq!((r.2, r.3), (132, 32));
        // Doubled for 192 dpi.
        let r = notch_layout(NotchMode::Rest, MON, 192, 0);
        assert_eq!((r.2, r.3, r.1), (88, 56, 12));
    }

    #[test]
    fn working_pill_follows_its_text_within_limits() {
        let short = notch_layout(NotchMode::Work, MON, 96, 10);
        assert_eq!(short.2, NOTCH_LISTEN_W);
        let mid = notch_layout(NotchMode::Work, MON, 96, 150);
        assert_eq!(mid.2, 150 + notch_text_pad(96));
        let long = notch_layout(NotchMode::Work, MON, 96, 5000);
        assert_eq!(long.2, NOTCH_WORK_MAX_W);
        assert_eq!(long.0, (1920 - NOTCH_WORK_MAX_W) / 2);
        // Never wider than a tiny screen.
        let tiny = notch_layout(NotchMode::Work, (0, 0, 200, 100), 96, 5000);
        assert_eq!(tiny.2, 200);
    }

    #[test]
    fn long_text_is_cut_to_fit() {
        let m = |t: &str| t.chars().count() as i32 * 10;
        assert_eq!(fit_text("hello", 50, m), "hello");
        let cut = fit_text("hello world", 60, m);
        assert_eq!(cut, "hello…");
        assert!(m(&cut) <= 60);
        assert_eq!(fit_text("abc", 5, m), "…");
    }

    #[test]
    fn idle_status_fades_but_busy_status_stays() {
        assert!(status_visible("Done", 100, Activity::Idle));
        assert!(!status_visible("Done", 60_000, Activity::Idle));
        assert!(status_visible("Clicking", 60_000, Activity::Working));
        assert!(!status_visible("", 0, Activity::Working));
    }

    #[test]
    fn theme_and_dpi_settings() {
        assert!(want_dark(None, None));
        assert!(!want_dark(Some("light"), Some("Adwaita:dark")));
        assert!(!want_dark(None, Some("Adwaita:light")));
        assert!(want_dark(None, Some("Adwaita-dark")));
        assert_eq!(
            parse_xft_dpi("Xft.antialias:\t1\nXft.dpi:\t192\n"),
            Some(192)
        );
        assert_eq!(parse_xft_dpi("Xft.dpi: 120.0"), Some(120));
        assert_eq!(parse_xft_dpi("Xcursor.size: 24"), None);
        assert_eq!(parse_xft_dpi("Xft.dpi: 0"), None);
    }

    #[test]
    fn mask_merges_rows_and_skips_holes() {
        let mut cv = Canvas::new(10, 6);
        cv.fill_rect(1, 1, 4, 3, Rgb(1, 2, 3));
        cv.fill_rect(7, 1, 2, 3, Rgb(1, 2, 3));
        let r = cv.mask_rects();
        assert_eq!(r.len(), 2);
        assert_eq!((r[0].x, r[0].y, r[0].width, r[0].height), (1, 1, 4, 3));
        assert_eq!((r[1].x, r[1].y, r[1].width, r[1].height), (7, 1, 2, 3));
        assert!(Canvas::new(4, 4).mask_rects().is_empty());
    }

    #[test]
    fn rounded_notch_has_cut_corners_and_a_full_middle() {
        let mut cv = Canvas::new(44, 28);
        cv.fill_round_rect(0, 0, 44, 28, 14, NOTCH_FILL);
        assert_eq!(cv.px[0], 0, "corner is see-through");
        assert_ne!(cv.px[(14 * 44 + 22) as usize], 0);
        assert_ne!(
            cv.px[(14 * 44) as usize],
            0,
            "middle of the left edge is in"
        );
        let bytes = cv.image_bytes(false);
        let i = (14 * 44 + 22) as usize * 4;
        assert_eq!(
            &bytes[i..i + 3],
            &[NOTCH_FILL.2, NOTCH_FILL.1, NOTCH_FILL.0]
        );
    }

    #[test]
    fn geist_measures_and_draws_text() {
        let mut t = Text::new().unwrap();
        let w = t.width("Listening…", 13.0);
        assert!((50..100).contains(&w), "width {w}");
        let mut cv = Canvas::new(120, 24);
        cv.fill_rect(0, 0, 120, 24, NOTCH_FILL);
        t.draw(&mut cv, 4, 17, "Hi", 13.0, NOTCH_TEXT);
        assert!(cv.px.iter().any(|&p| p == rgb(NOTCH_TEXT)));
    }

    /// Needs an X server; leaves the overlay up for a few seconds so a
    /// screenshot can be taken: `xvfb-run -a cargo test -- --ignored live_x_`.
    #[test]
    #[ignore]
    fn live_x_overlay_shows_notch_and_drawings() {
        start().expect("overlay starts");
        overlay_working(true);
        overlay_status("Clicking Save in the dialog");
        overlay_add(Shape::Rect {
            x: 200,
            y: 300,
            w: 160,
            h: 48,
            label: "Save".into(),
        });
        overlay_add(Shape::Dot {
            x: 600,
            y: 400,
            label: "here".into(),
        });
        overlay_add(Shape::Arrow {
            x1: 700,
            y1: 600,
            x2: 900,
            y2: 500,
        });
        overlay_add(Shape::Circle {
            x: 1000,
            y: 300,
            r: 40,
        });
        let secs: u64 = std::env::var("OVERLAY_HOLD_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(1);
        std::thread::sleep(Duration::from_secs(secs));
        assert!(SHOWN.load(Ordering::SeqCst));
        overlay_working(false);
        overlay_listening(true);
        std::thread::sleep(Duration::from_secs(secs));
        quit();
        assert!(!SHOWN.load(Ordering::SeqCst));
    }

    #[test]
    fn drawings_cover_their_shapes_and_clip_to_the_screen() {
        let mut t = Text::new().unwrap();
        let shapes = vec![
            Shape::Rect {
                x: 100,
                y: 100,
                w: 80,
                h: 40,
                label: "Save".into(),
            },
            Shape::Dot {
                x: 400,
                y: 300,
                label: String::new(),
            },
        ];
        let (at, cv) = draw_shapes(&mut t, &shapes, MON, 96, true).unwrap();
        assert!(at.0 <= 100 && at.1 < 100 - 22 && at.0 + at.2 >= 400 && at.1 + at.3 >= 300);
        assert_eq!((cv.w, cv.h), (at.2, at.3));
        // The inside of the rectangle stays see-through.
        let (ix, iy) = (140 - at.0, 120 - at.1);
        assert_eq!(cv.px[(iy * cv.w + ix) as usize], 0);
        assert!(!cv.mask_rects().is_empty());
        // Off screen entirely: nothing to show.
        let off = vec![Shape::Circle {
            x: -500,
            y: -500,
            r: 10,
        }];
        assert!(draw_shapes(&mut t, &off, MON, 96, true).is_none());
        assert_eq!(clip_rect((-10, -10, 30, 30), MON), Some((0, 0, 20, 20)));
    }
}
