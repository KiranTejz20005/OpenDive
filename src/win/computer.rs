//! `WinComputer`: the real machine. Screenshots of the monitor under the
//! pointer (or one window in private mode), SendInput for the mouse and
//! keyboard, UI Automation for `#N` elements, the overlay for drawings.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_NULL,
};

use super::capture::{self, Grabber, Monitor};
use super::input::Input;
use super::shell::{self, Opened};
use super::ui::{self, Shape};
use super::uia::{Op, Pending, Uia};
use crate::commands::{Command, HoldKey, Verb};
use crate::computer::{Computer, Settled, make_frame};
use crate::elements::ElementTable;
use crate::image::{Frame, Rgb, fit_size, thumbnail};

/// How often settling looks at the screen.
const POLL: Duration = Duration::from_millis(50);
/// After the screen first changes, how long settling waits for it to hold still.
const SETTLE_MAX: Duration = Duration::from_millis(300);
/// Typing, pointer moves and scrolls show at once when they show at all.
const QUICK_LIMIT: Duration = Duration::from_millis(900);
/// Cells that must move before a small change (a typed word) counts.
const MIN_CELLS: usize = 3;

/// The last action before a settle, which decides what counts as a reaction.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Acted {
    /// Click, double, element press, Return: only a clear change counts, and
    /// the whole timeout is used (the brain reports "no visible change").
    Strict,
    /// Typed text: a few changed cells count; the wait is short.
    Typing,
    /// Pointer move, scroll, drag, element focus: as typing.
    Pointer,
    /// Other keys, holds, open: a small change counts, the full timeout.
    Other,
}

fn acted(verb: &Verb) -> Acted {
    match verb {
        Verb::Click { .. } | Verb::Double { .. } | Verb::ElPress { .. } => Acted::Strict,
        Verb::Press { keys } if keys.iter().any(|k| k == "return") => Acted::Strict,
        Verb::Type { .. } | Verb::ElType { .. } => Acted::Typing,
        Verb::Move { .. } | Verb::Scroll { .. } | Verb::Drag { .. } | Verb::ElFocus { .. } => {
            Acted::Pointer
        }
        _ => Acted::Other,
    }
}

pub struct WinComputer {
    input: Input,
    uia: Option<Uia>,
    /// Private mode: the window that was in front when the task began.
    private: Option<isize>,
    monitor: Monitor,
    /// Screenshot bitmap and DC, kept between frames of a task.
    grabber: Grabber,
    last: Option<Rgb>,
    /// Thumbnail of the screen before the latest actions: the last frame the
    /// model saw, or where the last settle ended. Settling compares with this,
    /// so a reaction that is already on screen when it starts still counts.
    base: Option<Vec<u8>>,
    /// The last successful mutating command since the last settle.
    acted: Option<Acted>,
    /// Elements being read for the latest frame.
    pending: Option<Pending>,
    /// The agent asked for elements after the last frame, so read them early.
    prefetch: bool,
    start: Instant,
    seq: u64,
    threshold: f64,
}

impl WinComputer {
    pub fn new(private_mode: bool, elements: bool, change_threshold: f64) -> Self {
        let mut c = WinComputer {
            input: Input::default(),
            uia: None,
            private: None,
            monitor: capture::current_monitor(),
            grabber: Grabber::default(),
            last: None,
            base: None,
            acted: None,
            pending: None,
            prefetch: true,
            start: Instant::now(),
            seq: 0,
            threshold: 1.5,
        };
        c.begin(private_mode, elements, change_threshold);
        c
    }

    /// Get ready for a new task. The UI Automation worker (its thread, COM
    /// set-up and loaded proxies) carries over from the last task.
    pub fn begin(&mut self, private_mode: bool, elements: bool, change_threshold: f64) {
        self.private = private_mode
            .then(|| unsafe { GetForegroundWindow() }.0 as isize)
            .filter(|h| *h != 0);
        if !elements {
            self.uia = None;
        } else if self.uia.is_none() {
            self.uia = Some(Uia::start());
        }
        self.monitor = capture::current_monitor();
        self.last = None;
        self.base = None;
        self.acted = None;
        self.pending = None;
        self.prefetch = true;
        self.start = Instant::now();
        self.seq = 0;
        self.threshold = change_threshold.max(0.5);
    }

    /// Between tasks: give back the screenshot memory and element references.
    pub fn idle(&mut self) {
        self.grabber.free();
        self.last = None;
        self.base = None;
        self.pending = None;
        if let Some(u) = &self.uia {
            u.forget();
        }
    }

    /// Load UI Automation now, so the first task's first read is not the slow one.
    pub fn warm(&self) {
        if let Some(u) = &self.uia {
            u.warm();
        }
    }

    /// A screenshot and its change-detection thumbnail. The previous frame's
    /// image buffer is reused.
    fn grab(&mut self) -> Result<(Rgb, [i32; 4], String, Vec<u8>), String> {
        if let Some(h) = self.private {
            let (img, rect) = capture::grab_window_with(&mut self.grabber, HWND(h as *mut _))?;
            let t = thumbnail(&img);
            return Ok((img, rect, "window".into(), t));
        }
        self.monitor = capture::current_monitor();
        let rect = self.monitor.rect;
        let (w, h) = (rect[2] as usize, rect[3] as usize);
        let px = self.grabber.grab(rect)?;
        let t = capture::bgra_thumb(px, w, h);
        let mut img = self.last.take().unwrap_or_default();
        capture::bgra_into(&mut img, px, w, h);
        Ok((img, rect, self.monitor.index.to_string(), t))
    }

    /// Only the thumbnail, of the same monitor or window as the last frame:
    /// what settling polls (one BitBlt and a small sum, no image copy).
    fn poll_thumb(&mut self) -> Option<Vec<u8>> {
        if let Some(h) = self.private {
            let (img, _) = capture::grab_window_with(&mut self.grabber, HWND(h as *mut _)).ok()?;
            return Some(thumbnail(&img));
        }
        let rect = self.monitor.rect;
        let px = self.grabber.grab(rect).ok()?;
        Some(capture::bgra_thumb(px, rect[2] as usize, rect[3] as usize))
    }

    /// A clear change (mean difference over the threshold) or, unless
    /// `strict`, a small one in a few cells (a typed word).
    fn moved(&self, a: &[u8], b: &[u8], strict: bool) -> bool {
        let (mean, cells) = capture::thumb_delta(a, b);
        mean >= self.threshold || (!strict && cells >= MIN_CELLS)
    }

    /// Wait until the screen has been quiet for `quiet` (at least `min`, at
    /// most `max`): Start search filling in its results.
    fn wait_quiet(&mut self, min: Duration, quiet: Duration, max: Duration) {
        let t0 = Instant::now();
        let mut prev = self.poll_thumb();
        let mut calm = Instant::now();
        while t0.elapsed() < max && !super::hook::should_halt() {
            std::thread::sleep(POLL);
            let cur = self.poll_thumb();
            if let (Some(a), Some(b)) = (&prev, &cur)
                && self.moved(a, b, false)
            {
                calm = Instant::now();
            }
            prev = cur;
            if t0.elapsed() >= min && calm.elapsed() >= quiet {
                break;
            }
        }
    }

    /// Carry out one command.
    fn run(&mut self, cmd: &Command, frame: &Frame) -> Result<(), String> {
        match &cmd.verb {
            Verb::Move { x, y } => {
                let (sx, sy) = Self::pt(frame, *x, *y);
                self.input.move_to(sx, sy)
            }
            Verb::Click {
                x,
                y,
                button,
                count,
            } => {
                let (sx, sy) = Self::pt(frame, *x, *y);
                self.input.click(sx, sy, *button, *count)
            }
            Verb::Double { x, y } => {
                let (sx, sy) = Self::pt(frame, *x, *y);
                self.input.click(sx, sy, crate::commands::Button::Left, 2)
            }
            Verb::Drag { x1, y1, x2, y2 } => self
                .input
                .drag(Self::pt(frame, *x1, *y1), Self::pt(frame, *x2, *y2)),
            Verb::Scroll { x, y, dx, dy } => {
                let (sx, sy) = Self::pt(frame, *x, *y);
                self.input
                    .scroll(sx, sy, frame.scale_len(*dx), frame.scale_len(*dy))
            }
            Verb::Type { text } => self.input.type_text(text),
            Verb::Press { keys } => self.input.press(keys),
            Verb::Hold(HoldKey::Key(k)) => self.input.hold_key(k),
            Verb::Hold(HoldKey::Mouse(b)) => self.input.hold_mouse(*b),
            Verb::Hold(HoldKey::All) => Err("hold needs a key or button".into()),
            Verb::Release(HoldKey::Key(k)) => self.input.release_key(k),
            Verb::Release(HoldKey::Mouse(b)) => self.input.release_mouse(*b),
            Verb::Release(HoldKey::All) => {
                self.input.release_all();
                Ok(())
            }
            Verb::Wait { ms } => {
                // In slices, so Esc twice ends a long wait at once.
                let end = Instant::now() + Duration::from_millis((*ms).clamp(0, 10_000) as u64);
                while let Some(left) = end.checked_duration_since(Instant::now()) {
                    if left.is_zero() || super::hook::should_halt() {
                        break;
                    }
                    std::thread::sleep(left.min(POLL));
                }
                Ok(())
            }
            Verb::Open { text } => self.open(text),
            Verb::ElPress { element, .. } => {
                let via_uia = self.uia.as_ref().map(|u| u.act(element.handle, Op::Press));
                match via_uia {
                    Some(Ok(())) => Ok(()),
                    _ => {
                        let (sx, sy) =
                            Self::element_screen(frame, cmd).ok_or("element has no position")?;
                        self.input.click(sx, sy, crate::commands::Button::Left, 1)
                    }
                }
            }
            Verb::ElFocus { element, .. } => {
                let via_uia = self.uia.as_ref().map(|u| u.act(element.handle, Op::Focus));
                match via_uia {
                    Some(Ok(())) => Ok(()),
                    _ => {
                        let (sx, sy) =
                            Self::element_screen(frame, cmd).ok_or("element has no position")?;
                        self.input.click(sx, sy, crate::commands::Button::Left, 1)
                    }
                }
            }
            Verb::ElType { element, text, .. } => {
                let focused = self.uia.as_ref().map(|u| u.act(element.handle, Op::Focus));
                if !matches!(focused, Some(Ok(()))) {
                    let (sx, sy) =
                        Self::element_screen(frame, cmd).ok_or("element has no position")?;
                    self.input.click(sx, sy, crate::commands::Button::Left, 1)?;
                }
                std::thread::sleep(Duration::from_millis(60));
                self.input.press(&["control".into(), "a".into()])?;
                self.input.type_text(text)
            }
            // Drawing-only and bookkeeping verbs are handled by show() and the brain.
            _ => Ok(()),
        }
    }

    fn pt(frame: &Frame, x: i64, y: i64) -> (i32, i32) {
        frame.to_screen(x, y)
    }

    fn element_screen(frame: &Frame, cmd: &Command) -> Option<(i32, i32)> {
        let e = cmd.verb.element()?;
        let (cx, cy) = e.center();
        Some(frame.to_screen(cx as i64, cy as i64))
    }

    fn open(&mut self, name: &str) -> Result<(), String> {
        let before = unsafe { GetForegroundWindow() };
        let r = match shell::open(name) {
            Opened::Activated => return Ok(()),
            Opened::Refused => {
                return Err(format!(
                    "refused to open {name}: that kind of link isn't allowed"
                ));
            }
            Opened::Launched => Ok(()),
            Opened::NeedsSearch => {
                // Start menu search: Win, type, Enter. Wait for Start to take
                // the keyboard (not a fixed 450 ms), then for the results to
                // stop changing (not a fixed 700 ms), so Enter opens the best
                // match for the whole name.
                self.input.press(&["cmd".to_string()])?;
                let end = Instant::now() + Duration::from_millis(600);
                while Instant::now() < end && !is_start(unsafe { GetForegroundWindow() }) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                std::thread::sleep(Duration::from_millis(80));
                self.input.type_text(name)?;
                self.wait_quiet(
                    Duration::from_millis(400),
                    Duration::from_millis(150),
                    Duration::from_millis(1200),
                );
                self.input.press(&["return".to_string()])
            }
        };
        // Give the new window up to 5 s to come to the front, so the next
        // keystrokes land in it and not in whatever was there before.
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            let now = unsafe { GetForegroundWindow() };
            if !now.is_invalid() && now != before && !is_start(now) {
                // In front; once its thread answers a message it has finished
                // creating its window, so a short pause is enough for focus.
                unsafe {
                    SendMessageTimeoutW(
                        now,
                        WM_NULL,
                        WPARAM(0),
                        LPARAM(0),
                        SMTO_ABORTIFHUNG,
                        1000,
                        None,
                    );
                }
                std::thread::sleep(Duration::from_millis(150));
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        r
    }
}

/// The Start menu or its search box (Windows 10 and 11).
fn is_start(h: HWND) -> bool {
    !h.is_invalid()
        && shell::process_name(h).is_some_and(|p| {
            [
                "SearchHost",
                "StartMenuExperienceHost",
                "SearchApp",
                "SearchUI",
                "ShellExperienceHost",
            ]
            .iter()
            .any(|s| p.eq_ignore_ascii_case(s) || p.eq_ignore_ascii_case(&format!("{s}.exe")))
        })
}

impl Computer for WinComputer {
    fn frame(&mut self, max_edge: usize, quality: u8) -> Result<Frame, String> {
        let (img, rect, display, thumb) = self.grab()?;
        self.seq += 1;
        // Read the elements while the frame is scaled and encoded, when the
        // agent asked for them after the last frame (it usually does).
        self.pending = None;
        if self.prefetch
            && let Some(u) = &self.uia
        {
            let (w, h) = fit_size(img.width, img.height, max_edge);
            self.pending = u.prefetch(rect, (w as u32, h as u32));
        }
        self.prefetch = false;
        let f = make_frame(
            &img,
            rect,
            &display,
            self.seq,
            self.start.elapsed().as_secs_f64(),
            max_edge,
            quality,
        );
        self.last = Some(img);
        self.base = Some(thumb);
        f
    }

    fn cursor(&self) -> Option<(i32, i32)> {
        capture::cursor()
    }

    fn elements(&mut self, frame: &Frame) -> Option<ElementTable> {
        let uia = self.uia.as_ref()?;
        self.prefetch = true;
        let size = (frame.width, frame.height);
        let list = match self.pending.take() {
            Some(p) if p.key == (frame.region, size) => uia.finish(p),
            _ => uia.read(frame.region, size),
        };
        if list.is_empty() {
            return None;
        }
        let name = shell::front_app().unwrap_or_else(|| "window".into());
        Some(ElementTable::build(name, frame.width, frame.height, list))
    }

    fn execute(
        &mut self,
        cmd: &Command,
        frame: &Frame,
        _table: Option<&ElementTable>,
    ) -> Result<(), String> {
        if cmd.verb.mutates() && !super::hook::HOOK_ALIVE.load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err("the Esc twice stop is not running, so I won't touch the mouse or keyboard; restart OpenDive".into());
        }
        let r = self.run(cmd, frame);
        if r.is_ok() && cmd.verb.mutates() {
            self.acted = Some(acted(&cmd.verb));
        }
        r
    }

    fn inspect(&mut self, frame: &Frame, x: i64, y: i64, w: i64, h: i64) -> Result<Frame, String> {
        let img = match &self.last {
            Some(i) => i.clone(),
            None => self.grab()?.0,
        };
        // Crop in image pixels (the region's own coordinates).
        let (sx, sy) = frame.to_screen(x, y);
        let ix = (sx - frame.region[0]).max(0) as usize;
        let iy = (sy - frame.region[1]).max(0) as usize;
        let sw = frame.scale_len(w).max(1) as usize;
        let sh = frame.scale_len(h).max(1) as usize;
        let crop = img.crop(ix, iy, sw, sh);
        make_frame(
            &crop,
            [sx, sy, crop.width as i32, crop.height as i32],
            "inspect",
            frame.seq,
            frame.t,
            1280,
            80,
        )
    }

    fn release_all(&mut self) -> Vec<String> {
        self.input.release_all()
    }

    fn show(&mut self, cmd: &Command, frame: &Frame, _table: Option<&ElementTable>, dry_run: bool) {
        let tag = if dry_run { "would " } else { "" };
        let label = |s: &str| format!("{tag}{s}");
        let pt = |x: i64, y: i64| frame.to_screen(x, y);
        let shape = match &cmd.verb {
            Verb::Click { x, y, .. } | Verb::Double { x, y } | Verb::Move { x, y } => {
                let (sx, sy) = pt(*x, *y);
                Some(Shape::Dot {
                    x: sx,
                    y: sy,
                    label: label(cmd.verb.name()),
                })
            }
            Verb::Scroll { x, y, .. } => {
                let (sx, sy) = pt(*x, *y);
                Some(Shape::Dot {
                    x: sx,
                    y: sy,
                    label: label("scroll"),
                })
            }
            Verb::Drag { x1, y1, x2, y2 } | Verb::Arrow { x1, y1, x2, y2 } => {
                let (a, b) = pt(*x1, *y1);
                let (c, d) = pt(*x2, *y2);
                Some(Shape::Arrow {
                    x1: a,
                    y1: b,
                    x2: c,
                    y2: d,
                })
            }
            Verb::PointAt { x, y, label: l } => {
                let (sx, sy) = pt(*x, *y);
                Some(Shape::Dot {
                    x: sx,
                    y: sy,
                    label: l.clone(),
                })
            }
            Verb::Circle { x, y, r } => {
                let (sx, sy) = pt(*x, *y);
                Some(Shape::Circle {
                    x: sx,
                    y: sy,
                    r: frame.scale_len(*r).max(8),
                })
            }
            Verb::Highlight { x, y, w, h } => {
                let (sx, sy) = pt(*x, *y);
                Some(Shape::Rect {
                    x: sx,
                    y: sy,
                    w: frame.scale_len(*w),
                    h: frame.scale_len(*h),
                    label: String::new(),
                })
            }
            Verb::ElPress { element, .. }
            | Verb::ElType { element, .. }
            | Verb::ElFocus { element, .. }
            | Verb::ElPoint { element, .. } => {
                let (sx, sy) = pt(element.x as i64, element.y as i64);
                let l = match &cmd.verb {
                    Verb::ElPoint { label: l, .. } if !l.is_empty() => l.clone(),
                    _ => label(&element.name()),
                };
                Some(Shape::Rect {
                    x: sx,
                    y: sy,
                    w: frame.scale_len(element.w as i64),
                    h: frame.scale_len(element.h as i64),
                    label: l,
                })
            }
            Verb::Clear => {
                ui::overlay_clear();
                None
            }
            _ => None,
        };
        if let Some(s) = shape {
            ui::overlay_add(s);
        }
    }

    fn clear_overlay(&mut self) {
        ui::overlay_clear();
    }

    /// Settle: poll every 50 ms against the screen as it was before the
    /// actions (the last frame), so a reaction that is already there counts at
    /// once, then return when it has held still for one poll. A click or
    /// Return needs a clear change and may use the whole timeout; typing and
    /// pointer moves count a few changed cells and give up after 900 ms; with
    /// no action since the last look it checks once.
    fn wait_change(&mut self, timeout: Duration) -> bool {
        let t0 = Instant::now();
        let acted = self.acted.take();
        let Some(base) = self.base.take().or_else(|| self.poll_thumb()) else {
            std::thread::sleep(timeout.min(Duration::from_millis(300)));
            return false;
        };
        let (limit, strict) = match acted {
            None => (Duration::ZERO, false),
            Some(Acted::Strict) => (timeout, true),
            Some(Acted::Typing) | Some(Acted::Pointer) => (timeout.min(QUICK_LIMIT), false),
            Some(Acted::Other) => (timeout, false),
        };
        // The thumbnail that showed the change, and when.
        let mut moving: Option<(Vec<u8>, Instant)> = None;
        loop {
            let Some(cur) = self.poll_thumb() else {
                return moving.is_some();
            };
            if let Some((prev, since)) = &moving {
                if !self.moved(prev, &cur, false) || since.elapsed() >= SETTLE_MAX {
                    self.base = Some(cur);
                    return true;
                }
                moving = Some((cur, *since));
            } else if self.moved(&base, &cur, strict) {
                moving = Some((cur, Instant::now()));
            } else if t0.elapsed() >= limit || super::hook::should_halt() {
                self.base = Some(cur);
                return false;
            }
            std::thread::sleep(POLL);
        }
    }

    /// Settle as `wait_change` does (against the frame the inputs were
    /// planned on, whose thumbnail `frame` kept), then hand the brain the
    /// screen as it stands now that it holds still: the next turn plans on it
    /// without its own screenshot or the fixed pause after a change, and the
    /// elements for it are already being read.
    fn settle_after(
        &mut self,
        _before: &Frame,
        timeout: Duration,
        max_edge: usize,
        quality: u8,
    ) -> Settled {
        let changed = self.wait_change(timeout);
        Settled {
            changed,
            frame: self.frame(max_edge, quality).ok(),
        }
    }

    fn front_app(&self) -> Option<String> {
        shell::front_app()
    }
}
