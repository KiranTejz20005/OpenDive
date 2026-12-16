//! The brain's view of the machine: screenshots, the pointer, the front app's
//! elements, and command execution. `win::WinComputer` is the real one;
//! `FakeComputer` draws a blank screen and records commands (demo, tests,
//! `run --fake`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::commands::Command;
use crate::elements::{Element, ElementTable};
use crate::image::{Frame, Rgb, downscale, encode_jpeg};

pub trait Computer: Send {
    /// A fresh screenshot, scaled so its long edge is at most `max_edge`.
    fn frame(&mut self, max_edge: usize, quality: u8) -> Result<Frame, String>;
    /// The pointer, in screen pixels.
    fn cursor(&self) -> Option<(i32, i32)>;
    /// The front app's accessibility elements, in `frame` pixels.
    fn elements(&mut self, _frame: &Frame) -> Option<ElementTable> {
        None
    }
    /// Run one command (coordinates in `frame` pixels).
    fn execute(
        &mut self,
        cmd: &Command,
        frame: &Frame,
        table: Option<&ElementTable>,
    ) -> Result<(), String>;
    /// A full-resolution crop of a frame region, as its own frame.
    fn inspect(&mut self, frame: &Frame, x: i64, y: i64, w: i64, h: i64) -> Result<Frame, String>;
    /// Release every held key and button; returns what was released.
    fn release_all(&mut self) -> Vec<String>;
    /// Draw where a command acts (or would act, in dry run).
    fn show(
        &mut self,
        _cmd: &Command,
        _frame: &Frame,
        _table: Option<&ElementTable>,
        _dry_run: bool,
    ) {
    }
    /// Clear the overlay drawings.
    fn clear_overlay(&mut self) {}
    /// Wait until the screen changes; false on timeout.
    fn wait_change(&mut self, timeout: Duration) -> bool {
        std::thread::sleep(timeout.min(Duration::from_millis(200)));
        false
    }
    /// Let the screen react to the inputs sent since `before` (the frame
    /// those inputs were planned on). Wait up to `timeout` for the screen to
    /// differ from `before`, then until it holds still briefly, and return
    /// the frame captured then (scaled like [`Computer::frame`]): the next
    /// turn plans on it instead of taking another screenshot. A change that
    /// landed before this call still counts, because the comparison is with
    /// `before`, not with a screenshot taken now.
    ///
    /// The default only calls [`Computer::wait_change`] and returns no frame;
    /// the brain then takes a fresh screenshot itself.
    fn settle_after(
        &mut self,
        _before: &Frame,
        timeout: Duration,
        _max_edge: usize,
        _quality: u8,
    ) -> Settled {
        Settled {
            changed: self.wait_change(timeout),
            frame: None,
        }
    }
    /// The front app's name, when known.
    fn front_app(&self) -> Option<String> {
        None
    }
}

/// What [`Computer::settle_after`] saw.
#[derive(Debug, Clone, Default)]
pub struct Settled {
    /// The screen differs from the frame the inputs were planned on.
    pub changed: bool,
    /// The screen as it stood once it held still, ready for the next turn.
    /// None: take a fresh screenshot.
    pub frame: Option<Frame>,
}

/// Turn a captured screen image into the frame the model sees.
pub fn make_frame(
    img: &Rgb,
    region: [i32; 4],
    display: &str,
    seq: u64,
    t: f64,
    max_edge: usize,
    quality: u8,
) -> Result<Frame, String> {
    let small = downscale(img, max_edge);
    let jpeg = encode_jpeg(&small, quality)?;
    Ok(Frame {
        seq,
        t,
        width: small.width as u32,
        height: small.height as u32,
        jpeg: Arc::new(jpeg),
        region,
        display: display.into(),
    })
}

/// A blank 1920x1080 screen with one fake button; records what it is asked to do.
pub struct FakeComputer {
    pub screen: Rgb,
    pub log: Vec<String>,
    pub held: Vec<String>,
    pub elements: Vec<Element>,
    start: Instant,
    seq: u64,
}

impl Default for FakeComputer {
    fn default() -> Self {
        let mut screen = Rgb::new(1920, 1080);
        for y in 0..1080 {
            for x in 0..1920 {
                let i = (y * 1920 + x) * 3;
                screen.data[i] = (x / 8) as u8;
                screen.data[i + 1] = (y / 5) as u8;
                screen.data[i + 2] = 160;
            }
        }
        FakeComputer {
            screen,
            log: Vec::new(),
            held: Vec::new(),
            elements: Vec::new(),
            start: Instant::now(),
            seq: 0,
        }
    }
}

impl Computer for FakeComputer {
    fn frame(&mut self, max_edge: usize, quality: u8) -> Result<Frame, String> {
        self.seq += 1;
        make_frame(
            &self.screen,
            [0, 0, 1920, 1080],
            "0",
            self.seq,
            self.start.elapsed().as_secs_f64(),
            max_edge,
            quality,
        )
    }
    fn cursor(&self) -> Option<(i32, i32)> {
        Some((960, 540))
    }
    fn elements(&mut self, frame: &Frame) -> Option<ElementTable> {
        if self.elements.is_empty() {
            return None;
        }
        Some(ElementTable::build(
            "fake".into(),
            frame.width,
            frame.height,
            self.elements.clone(),
        ))
    }
    fn execute(
        &mut self,
        cmd: &Command,
        _frame: &Frame,
        _table: Option<&ElementTable>,
    ) -> Result<(), String> {
        self.log.push(cmd.raw.clone());
        if let crate::commands::Verb::Hold(k) = &cmd.verb {
            self.held.push(crate::safety::hold_name(k));
        }
        Ok(())
    }
    fn inspect(&mut self, frame: &Frame, x: i64, y: i64, w: i64, h: i64) -> Result<Frame, String> {
        let (sx, sy) = frame.to_screen(x, y);
        let sw = frame.scale_len(w).max(1) as usize;
        let sh = frame.scale_len(h).max(1) as usize;
        let crop = self
            .screen
            .crop(sx.max(0) as usize, sy.max(0) as usize, sw, sh);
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
        std::mem::take(&mut self.held)
    }
}
