//! `WinComputer`: the real machine. Screenshots of the monitor under the
//! pointer (or one window in private mode), SendInput for the mouse and
//! keyboard, UI Automation for `#N` elements, the overlay for drawings.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

use super::capture::{self, Monitor};
use super::input::Input;
use super::shell::{self, Opened};
use super::ui::{self, Shape};
use super::uia::{Op, Uia};
use crate::commands::{Command, HoldKey, Verb};
use crate::computer::{Computer, make_frame};
use crate::elements::ElementTable;
use crate::image::{Frame, Rgb, diff_score, thumbnail};

pub struct WinComputer {
    input: Input,
    uia: Option<Uia>,
    /// Private mode: the window that was in front when the task began.
    private: Option<isize>,
    monitor: Monitor,
    last: Option<Rgb>,
    start: Instant,
    seq: u64,
    threshold: f64,
}

impl WinComputer {
    pub fn new(private_mode: bool, elements: bool, change_threshold: f64) -> Self {
        let private = private_mode
            .then(|| unsafe { GetForegroundWindow() }.0 as isize)
            .filter(|h| *h != 0);
        WinComputer {
            input: Input::default(),
            uia: elements.then(Uia::start),
            private,
            monitor: capture::current_monitor(),
            last: None,
            start: Instant::now(),
            seq: 0,
            threshold: change_threshold.max(0.5),
        }
    }

    fn grab(&mut self) -> Result<(Rgb, [i32; 4], String), String> {
        if let Some(h) = self.private {
            let (img, rect) = capture::grab_window(HWND(h as *mut _))?;
            return Ok((img, rect, "window".into()));
        }
        self.monitor = capture::current_monitor();
        let img = capture::grab(self.monitor.rect)?;
        Ok((img, self.monitor.rect, self.monitor.index.to_string()))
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
                // Start menu search: Win, type, Enter.
                self.input.press(&["cmd".to_string()])?;
                std::thread::sleep(Duration::from_millis(450));
                self.input.type_text(name)?;
                std::thread::sleep(Duration::from_millis(700));
                self.input.press(&["return".to_string()])
            }
        };
        // Give the new window up to 5 s to come to the front, so the next
        // keystrokes land in it and not in whatever was there before.
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            let now = unsafe { GetForegroundWindow() };
            if !now.is_invalid()
                && now != before
                && !shell::process_name(now).is_some_and(|p| {
                    p.eq_ignore_ascii_case("SearchHost.exe")
                        || p.eq_ignore_ascii_case("StartMenuExperienceHost.exe")
                })
            {
                std::thread::sleep(Duration::from_millis(300));
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        r
    }
}

impl Computer for WinComputer {
    fn frame(&mut self, max_edge: usize, quality: u8) -> Result<Frame, String> {
        let (img, rect, display) = self.grab()?;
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
        f
    }

    fn cursor(&self) -> Option<(i32, i32)> {
        capture::cursor()
    }

    fn elements(&mut self, frame: &Frame) -> Option<ElementTable> {
        let uia = self.uia.as_ref()?;
        let list = uia.read(frame.region, (frame.width, frame.height));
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
                std::thread::sleep(Duration::from_millis((*ms).clamp(0, 10_000) as u64));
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

    fn wait_change(&mut self, timeout: Duration) -> bool {
        let Ok((first, _, _)) = self.grab() else {
            std::thread::sleep(timeout.min(Duration::from_millis(300)));
            return false;
        };
        let base = thumbnail(&first);
        let end = Instant::now() + timeout;
        while Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
            if let Ok((img, _, _)) = self.grab()
                && diff_score(Some(&base), &thumbnail(&img)) >= self.threshold
            {
                return true;
            }
        }
        false
    }

    fn front_app(&self) -> Option<String> {
        shell::front_app()
    }
}
