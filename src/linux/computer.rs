//! The Linux `Computer`: capture, input and app launching for the agent.
//!
//! `LinuxComputer` mirrors `win::WinComputer`: screenshots of the monitor
//! under the pointer (or the active window's rectangle in private mode),
//! XTEST for the mouse and keyboard, and the same settle logic, which
//! compares the screen with the frame the turn was planned on. Accessibility
//! elements (AT-SPI) are not read yet, so `elements()` gives None and `#N`
//! commands act at the element's position. Drawings go to the overlay.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::capture::{self, Grabber, Monitor};
use super::input::Input;
use super::overlay::{self, Shape};
use super::shell::{self, Opened};
use crate::commands::{Button, Command, HoldKey, Verb};
use crate::computer::{Computer, Settled, make_frame};
use crate::elements::ElementTable;
use crate::image::{Frame, Rgb};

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
    /// the whole timeout is used.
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

pub struct LinuxComputer {
    input: Input,
    /// Private mode: the window that was in front when the task began.
    private: Option<u32>,
    monitor: Monitor,
    /// Shared-memory segment and buffers, kept between frames of a task.
    grabber: Grabber,
    last: Option<Rgb>,
    /// Thumbnail of the screen before the latest actions: the last frame the
    /// model saw, or where the last settle ended.
    base: Option<Vec<u8>>,
    /// The last successful mutating command since the last settle.
    acted: Option<Acted>,
    start: Instant,
    seq: u64,
    threshold: f64,
}

impl LinuxComputer {
    /// `elements` is accepted for parity with Windows; AT-SPI is not read yet.
    pub fn new(private_mode: bool, elements: bool, change_threshold: f64) -> Self {
        let mut c = LinuxComputer {
            input: Input::default(),
            private: None,
            monitor: capture::current_monitor(),
            grabber: Grabber::default(),
            last: None,
            base: None,
            acted: None,
            start: Instant::now(),
            seq: 0,
            threshold: 1.5,
        };
        c.begin(private_mode, elements, change_threshold);
        c
    }

    /// Get ready for a new task.
    pub fn begin(&mut self, private_mode: bool, _elements: bool, change_threshold: f64) {
        self.private = if private_mode {
            shell::active_window()
        } else {
            None
        };
        self.monitor = capture::current_monitor();
        self.last = None;
        self.base = None;
        self.acted = None;
        self.start = Instant::now();
        self.seq = 0;
        self.threshold = change_threshold.max(0.5);
    }

    /// Between tasks: give back the screenshot memory.
    pub fn idle(&mut self) {
        self.grabber.free();
        self.last = None;
        self.base = None;
    }

    /// Nothing to load ahead of the first task (kept for parity with Windows).
    pub fn warm(&self) {}

    /// The rectangle to capture: the private window, or the monitor under
    /// the pointer.
    fn target(&mut self, refresh_monitor: bool) -> Result<([i32; 4], String), String> {
        if let Some(w) = self.private {
            if !shell::window_exists(w) {
                return Err("the private-mode window was closed".into());
            }
            let r = shell::window_rect(w).ok_or("the private-mode window is not on screen")?;
            return Ok((r, "window".into()));
        }
        if refresh_monitor {
            self.monitor = capture::current_monitor();
        }
        Ok((self.monitor.rect, self.monitor.index.to_string()))
    }

    /// A screenshot and its change-detection thumbnail. The previous frame's
    /// image buffer is reused.
    fn grab(&mut self) -> Result<(Rgb, [i32; 4], String, Vec<u8>), String> {
        let (rect, display) = self.target(true)?;
        let (px, rect) = self.grabber.grab(rect)?;
        let (w, h) = (rect[2] as usize, rect[3] as usize);
        let t = capture::bgra_thumb(px, w, h);
        let mut img = self.last.take().unwrap_or_default();
        capture::bgra_into(&mut img, px, w, h);
        Ok((img, rect, display, t))
    }

    /// Only the thumbnail of the same monitor or window as the last frame:
    /// what settling polls.
    fn poll_thumb(&mut self) -> Option<Vec<u8>> {
        let (rect, _) = self.target(false).ok()?;
        let (px, rect) = self.grabber.grab(rect).ok()?;
        Some(capture::bgra_thumb(px, rect[2] as usize, rect[3] as usize))
    }

    /// A clear change (mean difference over the threshold) or, unless
    /// `strict`, a small one in a few cells (a typed word).
    fn moved(&self, a: &[u8], b: &[u8], strict: bool) -> bool {
        let (mean, cells) = capture::thumb_delta(a, b);
        mean >= self.threshold || (!strict && cells >= MIN_CELLS)
    }

    fn pt(frame: &Frame, x: i64, y: i64) -> (i32, i32) {
        frame.to_screen(x, y)
    }

    fn element_screen(frame: &Frame, cmd: &Command) -> Option<(i32, i32)> {
        let e = cmd.verb.element()?;
        let (cx, cy) = e.center();
        Some(frame.to_screen(cx as i64, cy as i64))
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
                self.input.click(sx, sy, Button::Left, 2)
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
                    if left.is_zero() || super::hotkey::should_halt() {
                        break;
                    }
                    std::thread::sleep(left.min(POLL));
                }
                Ok(())
            }
            Verb::Open { text } => self.open(text),
            // No AT-SPI yet: act at the element's position.
            Verb::ElPress { .. } | Verb::ElFocus { .. } => {
                let (sx, sy) = Self::element_screen(frame, cmd).ok_or("element has no position")?;
                self.input.click(sx, sy, Button::Left, 1)
            }
            Verb::ElType { text, .. } => {
                let (sx, sy) = Self::element_screen(frame, cmd).ok_or("element has no position")?;
                self.input.click(sx, sy, Button::Left, 1)?;
                std::thread::sleep(Duration::from_millis(60));
                self.input.press(&["control".into(), "a".into()])?;
                self.input.type_text(text)
            }
            // Drawing-only and bookkeeping verbs are handled by show() and the brain.
            _ => Ok(()),
        }
    }

    fn open(&mut self, name: &str) -> Result<(), String> {
        let before = shell::active_window();
        let how = shell::open(name);
        match how {
            Opened::Refused => {
                return Err(format!(
                    "refused to open {name}: that kind of link isn't allowed"
                ));
            }
            Opened::NeedsSearch => {
                return Err(format!(
                    "couldn't find an app, folder or file called {name:?}; try its exact name"
                ));
            }
            Opened::Activated | Opened::Launched => {}
        }
        // Give the window up to 5 s to come to the front (1 s for one that
        // was only activated), so the next keystrokes land in it and not in
        // whatever was there before.
        let limit = if how == Opened::Activated {
            Duration::from_secs(1)
        } else {
            Duration::from_secs(5)
        };
        let end = Instant::now() + limit;
        while Instant::now() < end {
            let now = shell::active_window();
            if now.is_some() && now != before {
                // Mapped and focused; a short pause lets it finish drawing.
                std::thread::sleep(Duration::from_millis(150));
                break;
            }
            if super::hotkey::should_halt() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        Ok(())
    }
}

impl Computer for LinuxComputer {
    fn frame(&mut self, max_edge: usize, quality: u8) -> Result<Frame, String> {
        let (img, rect, display, thumb) = self.grab()?;
        self.seq += 1;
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

    fn execute(
        &mut self,
        cmd: &Command,
        frame: &Frame,
        _table: Option<&ElementTable>,
    ) -> Result<(), String> {
        if cmd.verb.mutates() && !super::hotkey::HOOK_ALIVE.load(Ordering::SeqCst) {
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
                overlay::overlay_clear();
                None
            }
            _ => None,
        };
        if let Some(s) = shape {
            overlay::overlay_add(s);
        }
    }

    fn clear_overlay(&mut self) {
        overlay::overlay_clear();
    }

    /// Settle: poll every 50 ms against the screen as it was before the
    /// actions (the last frame), then return when it has held still for one
    /// poll. A click or Return needs a clear change and may use the whole
    /// timeout; typing and pointer moves count a few changed cells and give
    /// up after 900 ms; with no action since the last look it checks once.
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
            } else if t0.elapsed() >= limit || super::hotkey::should_halt() {
                self.base = Some(cur);
                return false;
            }
            std::thread::sleep(POLL);
        }
    }

    /// Settle as `wait_change` does (against the frame the inputs were
    /// planned on), then hand the brain the screen as it stands now that it
    /// holds still, so the next turn plans on it without its own screenshot.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actions_decide_how_settling_waits() {
        assert_eq!(
            acted(&Verb::Click {
                x: 1,
                y: 1,
                button: Button::Left,
                count: 1
            }),
            Acted::Strict
        );
        assert_eq!(
            acted(&Verb::Press {
                keys: vec!["return".into()]
            }),
            Acted::Strict
        );
        assert_eq!(
            acted(&Verb::Press {
                keys: vec!["tab".into()]
            }),
            Acted::Other
        );
        assert_eq!(acted(&Verb::Type { text: "x".into() }), Acted::Typing);
        assert_eq!(
            acted(&Verb::Scroll {
                x: 0,
                y: 0,
                dx: 0,
                dy: 5
            }),
            Acted::Pointer
        );
    }
}

/// Against a real X server: `xvfb-run -a cargo test --lib linux::computer -- --ignored`.
/// Makes its own window, which records the key and button events it gets,
/// and checks capture, the pointer, clicks, scrolls, drags, typing (including
/// characters the layout lacks), combos, settling, the front app and private mode.
#[cfg(test)]
mod x11_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};

    use x11rb::connection::Connection;
    use x11rb::protocol::Event;
    use x11rb::protocol::xproto::{
        AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask,
        InputFocus, PropMode, WindowClass,
    };
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    #[derive(Debug, Clone, PartialEq)]
    enum Got {
        Key(char, u16),
        KeySym(u32, u16),
        Button(u8, i16, i16),
        Release(u8, i16, i16),
    }

    fn keymap(c: &RustConnection) -> (u8, usize, Vec<u32>) {
        let s = c.setup();
        let r = c
            .get_keyboard_mapping(s.min_keycode, s.max_keycode - s.min_keycode + 1)
            .unwrap()
            .reply()
            .unwrap();
        (s.min_keycode, r.keysyms_per_keycode as usize, r.keysyms)
    }

    fn sym_char(ks: u32) -> Option<char> {
        match ks {
            0xff0d => Some('\n'),
            0xff09 => Some('\t'),
            0x20..=0x7e | 0xa0..=0xff => char::from_u32(ks),
            k if k & 0xff00_0000 == 0x0100_0000 => char::from_u32(k & 0x00ff_ffff),
            _ => None,
        }
    }

    /// Pixel value of an 8-bit colour for the root visual's masks.
    fn pixel(rgb: [u32; 3], masks: [u32; 3]) -> u32 {
        rgb.iter()
            .zip(masks)
            .map(|(&v, m)| {
                if m == 0 {
                    return 0;
                }
                let shift = m.trailing_zeros();
                let bits = (m >> shift).trailing_ones();
                ((v * ((1 << bits) - 1) / 255) << shift) & m
            })
            .fold(0, |a, b| a | b)
    }

    struct TestWin {
        conn: Arc<RustConnection>,
        win: u32,
        got: Arc<Mutex<Vec<Got>>>,
        stop: Arc<AtomicBool>,
        reader: Option<std::thread::JoinHandle<()>>,
    }

    impl TestWin {
        fn new(rect: [i16; 4], rgb: [u32; 3]) -> TestWin {
            let (conn, screen) = x11rb::connect(None).expect("needs $DISPLAY (run under xvfb-run)");
            let conn = Arc::new(conn);
            let s = conn.setup().roots[screen].clone();
            let masks = s
                .allowed_depths
                .iter()
                .flat_map(|d| d.visuals.iter())
                .find(|v| v.visual_id == s.root_visual)
                .map(|v| [v.red_mask, v.green_mask, v.blue_mask])
                .unwrap();
            let win = conn.generate_id().unwrap();
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                win,
                s.root,
                rect[0],
                rect[1],
                rect[2] as u16,
                rect[3] as u16,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new()
                    .background_pixel(pixel(rgb, masks))
                    .override_redirect(1)
                    .event_mask(
                        EventMask::KEY_PRESS
                            | EventMask::BUTTON_PRESS
                            | EventMask::BUTTON_RELEASE
                            | EventMask::EXPOSURE,
                    ),
            )
            .unwrap();
            conn.change_property8(
                PropMode::REPLACE,
                win,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                b"opendive-test\0OpenDiveTest\0",
            )
            .unwrap();
            conn.change_property8(
                PropMode::REPLACE,
                win,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                b"Typing target",
            )
            .unwrap();
            conn.map_window(win).unwrap();
            conn.flush().unwrap();
            conn.get_input_focus().unwrap().reply().unwrap();
            conn.set_input_focus(InputFocus::POINTER_ROOT, win, 0u32)
                .unwrap()
                .check()
                .unwrap();

            let got = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let (c2, g2, s2) = (conn.clone(), got.clone(), stop.clone());
            let (ready_tx, ready_rx) = mpsc::channel();
            let reader = std::thread::spawn(move || {
                // Translate keys the moment they arrive, with the map as it
                // stands then (re-read on MappingNotify), as an app does.
                let mut map = keymap(&c2);
                ready_tx.send(()).unwrap();
                while !s2.load(Ordering::SeqCst) {
                    let Ok(Some(ev)) = c2.poll_for_event() else {
                        std::thread::sleep(Duration::from_millis(1));
                        continue;
                    };
                    let rec = match ev {
                        Event::MappingNotify(_) => {
                            map = keymap(&c2);
                            None
                        }
                        Event::KeyPress(k) => {
                            let (min, per, syms) = &map;
                            let state = u16::from(k.state);
                            let at = |l: usize| syms[(k.detail - min) as usize * per + l];
                            let mut ks = if state & 1 != 0 && at(1) != 0 {
                                at(1)
                            } else {
                                at(0)
                            };
                            if state & 1 != 0 && at(1) == 0 && (0x61..=0x7a).contains(&ks) {
                                ks -= 0x20;
                            }
                            Some(match sym_char(ks) {
                                Some(c) => Got::Key(c, state),
                                None => Got::KeySym(ks, state),
                            })
                        }
                        Event::ButtonPress(b) => Some(Got::Button(b.detail, b.event_x, b.event_y)),
                        Event::ButtonRelease(b) => {
                            Some(Got::Release(b.detail, b.event_x, b.event_y))
                        }
                        _ => None,
                    };
                    if let Some(r) = rec {
                        g2.lock().unwrap().push(r);
                    }
                }
            });
            ready_rx.recv().unwrap();
            TestWin {
                conn,
                win,
                got,
                stop,
                reader: Some(reader),
            }
        }

        fn take(&self, settle_ms: u64) -> Vec<Got> {
            std::thread::sleep(Duration::from_millis(settle_ms));
            std::mem::take(&mut *self.got.lock().unwrap())
        }

        fn typed(&self) -> String {
            self.take(150)
                .into_iter()
                .filter_map(|g| match g {
                    Got::Key(c, _) => Some(c),
                    _ => None,
                })
                .collect()
        }

        fn recolor(&self, pixel: u32) {
            self.conn
                .change_window_attributes(
                    self.win,
                    &ChangeWindowAttributesAux::new().background_pixel(pixel),
                )
                .unwrap();
            self.conn.clear_area(false, self.win, 0, 0, 0, 0).unwrap();
            self.conn.flush().unwrap();
        }
    }

    impl Drop for TestWin {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(r) = self.reader.take() {
                let _ = r.join();
            }
            let _ = self.conn.destroy_window(self.win);
            let _ = self.conn.flush();
        }
    }

    #[test]
    #[ignore = "needs an X server: xvfb-run -a cargo test --lib linux::computer -- --ignored"]
    fn drives_a_real_x_server() {
        super::super::hotkey::HOOK_ALIVE.store(true, Ordering::SeqCst);
        let w = TestWin::new([100, 120, 400, 300], [255, 136, 0]);
        let x = capture::xconn().unwrap();
        eprintln!(
            "display format {:?}, MIT-SHM {}, wayland {}",
            x.format,
            x.shm,
            capture::wayland_session()
        );

        // Capture: the whole screen, and the window's colour where it stands.
        let mut c = LinuxComputer::new(false, true, 1.5);
        let t0 = Instant::now();
        let f = c.frame(1280, 70).unwrap();
        eprintln!(
            "frame {}x{} of {:?} in {:?} ({} JPEG bytes, shm {})",
            f.width,
            f.height,
            f.region,
            t0.elapsed(),
            f.jpeg.len(),
            c.grabber.uses_shm()
        );
        assert!(f.width > 0 && f.jpeg.starts_with(&[0xff, 0xd8]));
        let img = c.last.clone().unwrap();
        let p = img.pixel(300 - f.region[0] as usize, 250 - f.region[1] as usize);
        assert!(
            p[0] > 240 && (120..150).contains(&p[1]) && p[2] < 16,
            "orange window, got {p:?}"
        );
        let t1 = Instant::now();
        for _ in 0..10 {
            c.poll_thumb().unwrap();
        }
        eprintln!("settle poll (capture + thumbnail): {:?}", t1.elapsed() / 10);

        // Pointer and clicks, through `execute` with frame coordinates.
        let at = |sx: i32, sy: i32| f.from_screen(sx, sy).unwrap();
        let (fx, fy) = at(300, 270);
        let cmd = |raw: &str| {
            let ctx = crate::commands::Ctx {
                width: None,
                height: None,
                index: 0,
                elements: None,
            };
            match crate::commands::parse_line(raw, &ctx) {
                Some(crate::commands::Parsed::Cmd(c)) => c,
                other => panic!("{raw}: {other:?}"),
            }
        };
        c.execute(&cmd(&format!("move {fx} {fy}")), &f, None)
            .unwrap();
        let (cx, cy) = c.cursor().unwrap();
        assert!((cx - 300).abs() <= 2 && (cy - 270).abs() <= 2, "{cx},{cy}");
        c.execute(&cmd(&format!("click {fx} {fy}")), &f, None)
            .unwrap();
        let got = w.take(100);
        assert!(
            matches!(got.as_slice(), [Got::Button(1, bx, by), Got::Release(1, ..)]
                if (*bx - 200).abs() <= 2 && (*by - 150).abs() <= 2),
            "{got:?}"
        );
        c.execute(&cmd(&format!("double {fx} {fy}")), &f, None)
            .unwrap();
        assert_eq!(w.take(150).len(), 4);
        c.execute(&cmd(&format!("click {fx} {fy} right")), &f, None)
            .unwrap();
        assert!(matches!(w.take(100)[0], Got::Button(3, ..)));

        // Scroll down two notches (240 px), then left one.
        c.input.scroll(300, 270, 0, 240).unwrap();
        c.input.scroll(300, 270, -120, 0).unwrap();
        let buttons: Vec<u8> = w
            .take(100)
            .into_iter()
            .filter_map(|g| match g {
                Got::Button(b, ..) => Some(b),
                _ => None,
            })
            .collect();
        assert_eq!(buttons, vec![5, 5, 6]);

        // Drag inside the window.
        c.input.drag((150, 150), (400, 350)).unwrap();
        let got = w.take(100);
        assert!(
            matches!(
                got.as_slice(),
                [Got::Button(1, 50, 30), Got::Release(1, 300, 230)]
            ),
            "{got:?}"
        );

        // Typing: plain, shifted, punctuation, newline, and characters the
        // layout lacks (bound to a spare keycode for the moment).
        let before = keymap(&w.conn);
        let text = "Hello, World! 1+1=2 ~/a_b\n";
        c.execute(
            &cmd(&format!("type {}", crate::commands::quote(text))),
            &f,
            None,
        )
        .unwrap();
        assert_eq!(w.typed(), text);
        let t2 = Instant::now();
        let long = "the quick brown fox jumps over the lazy dog. ".repeat(4);
        c.input.type_text(&long).unwrap();
        eprintln!("typed {} chars in {:?}", long.len(), t2.elapsed());
        assert_eq!(w.typed(), long);
        let exotic = "é€ñ😀ß→€é";
        c.input.type_text(exotic).unwrap();
        assert_eq!(w.typed(), exotic);
        // More distinct missing characters than one batch holds.
        let many = "αβγδεζηθικλμνξοπρστυφχψω";
        c.input.type_text(many).unwrap();
        assert_eq!(w.typed(), many);
        assert_eq!(keymap(&w.conn), before, "spare keycodes are cleared again");

        // A combo: Control is held while "a" goes down.
        c.execute(&cmd("press ctrl+a"), &f, None).unwrap();
        let got = w.take(100);
        assert!(
            matches!(got.as_slice(), [Got::KeySym(0xffe3, 0), Got::Key('a', s)] if s & 4 != 0),
            "{got:?}"
        );
        c.execute(&cmd("press ctrl++"), &f, None).unwrap();
        let got = w.take(100);
        assert!(
            got.iter()
                .any(|g| matches!(g, Got::Key('+', s) if s & 5 == 5)),
            "{got:?}"
        );
        c.input.press(&["f5".into()]).unwrap();
        assert!(matches!(w.take(100)[..], [Got::KeySym(0xffc2, 0)]));
        c.input.press(&["volumeup".into()]).unwrap();
        assert!(matches!(w.take(100)[..], [Got::KeySym(0x1008_ff13, 0)]));
        assert_eq!(keymap(&w.conn), before);

        // Held modifiers are released by release_all.
        c.execute(&cmd("hold shift"), &f, None).unwrap();
        assert_eq!(c.release_all(), vec!["shift".to_string()]);
        let _ = w.take(50);
        c.input.type_text("q").unwrap();
        assert_eq!(w.typed(), "q");

        // Settling: no change after a move gives up quickly; a change counts.
        let f = c.frame(1280, 70).unwrap();
        c.execute(&cmd(&format!("move {fx} {fy}")), &f, None)
            .unwrap();
        let t3 = Instant::now();
        let s = c.settle_after(&f, Duration::from_secs(3), 1280, 70);
        assert!(!s.changed && s.frame.is_some());
        assert!(
            t3.elapsed() < Duration::from_millis(1500),
            "{:?}",
            t3.elapsed()
        );
        c.execute(&cmd(&format!("click {fx} {fy}")), &f, None)
            .unwrap();
        w.recolor(pixel([0, 90, 255], x.format.masks));
        let t4 = Instant::now();
        let s = c.settle_after(&f, Duration::from_secs(3), 1280, 70);
        eprintln!("settled on a change in {:?}", t4.elapsed());
        assert!(s.changed);
        let _ = w.take(50);

        // The front app (no window manager here: the focused window).
        let app = c.front_app().unwrap_or_default();
        eprintln!("front app: {app:?}");
        assert!(app.contains("Typing target"), "{app}");

        // Private mode captures only the front window.
        let mut p = LinuxComputer::new(true, false, 1.5);
        let pf = p.frame(1280, 70).unwrap();
        assert_eq!(pf.region, [100, 120, 400, 300]);
        assert_eq!(pf.display, "window");
        let crop = p.inspect(&pf, 10, 10, 50, 40).unwrap();
        assert_eq!((crop.width, crop.height), (50, 40));
        p.idle();
        c.idle();

        // Verbs that only draw are accepted (the overlay draws them).
        c.execute(&cmd("circle 10 10 5"), &f, None).unwrap();
    }
}
