//! `opendive bench`: how fast the loop is on this machine. Capture and JPEG
//! encode time per frame, the frame size sent to the model, and (with a
//! provider) time to first token for one planning call.

use std::time::Instant;

use crate::computer::Computer;
use crate::config::Config;
use crate::providers::{Message, Provider};

#[derive(Debug, Default)]
pub struct Bench {
    pub frames: usize,
    pub capture_ms: Vec<f64>,
    pub jpeg_kb: f64,
    pub size: (u32, u32),
    pub first_token_ms: Option<f64>,
    pub total_ms: Option<f64>,
    /// The same call again, on the connection the first one left open.
    pub warm_first_token_ms: Option<f64>,
    pub error: Option<String>,
    /// Screenshots that failed, with why.
    pub failed: Vec<String>,
}

fn median(v: &[f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap());
    s[s.len() / 2]
}

impl Bench {
    pub fn report(&self) -> Vec<String> {
        let mut out = vec![
            format!("frames: {} at {}x{}", self.frames, self.size.0, self.size.1),
            format!(
                "capture + scale + JPEG: median {:.1} ms, worst {:.1} ms",
                median(&self.capture_ms),
                self.capture_ms.iter().cloned().fold(0.0, f64::max)
            ),
            format!("JPEG size: {:.0} KB", self.jpeg_kb),
        ];
        if let Some(t) = self.first_token_ms {
            let again = self
                .warm_first_token_ms
                .map(|w| format!("; again on the open connection: {w:.0} ms"))
                .unwrap_or_default();
            out.push(format!(
                "model first token: {t:.0} ms, whole reply {:.0} ms{again}",
                self.total_ms.unwrap_or(0.0)
            ));
        }
        if !self.failed.is_empty() {
            out.push(format!(
                "failed screenshots: {} ({})",
                self.failed.len(),
                self.failed.join("; ")
            ));
        }
        if let Some(e) = &self.error {
            out.push(format!("model call failed: {e}"));
        }
        out
    }
}

pub fn run(
    cfg: &Config,
    computer: &mut dyn Computer,
    frames: usize,
    provider: Option<&dyn Provider>,
) -> Result<Bench, String> {
    let mut b = Bench::default();
    let mut last = None;
    for i in 0..frames.max(1) {
        let t = Instant::now();
        match computer.frame(cfg.max_edge, cfg.jpeg_quality) {
            Ok(f) if !f.jpeg.is_empty() => {
                b.capture_ms.push(t.elapsed().as_secs_f64() * 1000.0);
                b.size = (f.width, f.height);
                b.jpeg_kb = f.jpeg.len() as f64 / 1024.0;
                last = Some(f);
            }
            Ok(_) => b.failed.push(format!("sample {}: empty JPEG", i + 1)),
            Err(e) => b.failed.push(format!("sample {}: {e}", i + 1)),
        }
    }
    b.frames = b.capture_ms.len();
    if b.frames == 0 {
        return Err(format!("every screenshot failed: {}", b.failed.join("; ")));
    }
    if let (Some(p), Some(f)) = (provider, last) {
        let msgs = vec![
            Message::system("Reply with one short sentence describing the screenshot."),
            Message::user(format!("Screenshot: {}x{}", f.width, f.height)),
        ];
        match p.stream(&msgs, std::slice::from_ref(&f), 60, &mut |_| true) {
            Ok(t) => {
                b.first_token_ms = t.first_token_ms;
                b.total_ms = Some(t.total_ms);
                // Give the finished stream a moment to hand its connection
                // back, then measure a call that skips the handshake.
                std::thread::sleep(std::time::Duration::from_millis(50));
                if let Ok(t) = p.stream(&msgs, &[f], 60, &mut |_| true) {
                    b.warm_first_token_ms = t.first_token_ms;
                }
            }
            Err(e) => b.error = Some(e),
        }
    }
    Ok(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer::FakeComputer;
    use crate::providers::Fake;

    #[test]
    fn benches_the_fake_screen() {
        let cfg = Config::default();
        let mut c = FakeComputer::default();
        let p = Fake::demo();
        let b = run(&cfg, &mut c, 3, Some(&p)).unwrap();
        assert_eq!(b.frames, 3);
        assert_eq!(b.size, (1280, 720));
        assert!(b.jpeg_kb > 0.0);
        assert!(b.first_token_ms.is_some(), "{:?}", b);
        assert_eq!(b.report().len(), 4);
    }
}

// ------------------------------------------------- simulated loop timing

/// The agent loop against a simulated machine and model, no network: where a
/// request's time goes outside the model and the screenshot. The delays are
/// stand-ins for a real PC (see [`SimDelays`]); the brain's own work (settle,
/// elements, the gate, the prompt, JPEG encode) runs for real.
pub mod sim {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use crate::brain::{Agent, Signals, Ui};
    use crate::commands::Command;
    use crate::computer::{Computer, FakeComputer, Settled};
    use crate::config::{Config, Mode};
    use crate::elements::ElementTable;
    use crate::image::Frame;
    use crate::providers::{Message, OnText, Provider, Timing};

    #[derive(Debug, Clone, Copy)]
    pub struct SimDelays {
        /// Grabbing the screen (before scale and JPEG, which run for real).
        pub capture: Duration,
        /// Reading the front app's UI Automation elements.
        pub elements: Duration,
        /// Model: request sent to first token.
        pub first_token: Duration,
        /// Model: each further line of the reply.
        pub per_line: Duration,
        /// The screen shows an input's effect this long after it is sent.
        pub reaction: Duration,
    }

    impl Default for SimDelays {
        fn default() -> Self {
            SimDelays {
                capture: Duration::from_millis(30),
                elements: Duration::from_millis(60),
                first_token: Duration::from_millis(400),
                per_line: Duration::from_millis(20),
                reaction: Duration::from_millis(80),
            }
        }
    }

    /// Wall-clock totals, in ms.
    #[derive(Debug, Default, Clone)]
    pub struct LoopTiming {
        pub status: String,
        pub turns: u32,
        pub total_ms: f64,
        pub first_action_ms: Option<f64>,
        pub model_ms: f64,
        pub capture_ms: f64,
        pub captures: u32,
        pub elements_ms: f64,
        pub settle_ms: f64,
        /// total - model - capture: settle waits, sleeps, elements, the gate.
        pub overhead_ms: f64,
    }

    impl LoopTiming {
        pub fn report(&self) -> String {
            format!(
                "{} in {} turns: total {:.0} ms, first action {:.0} ms, model {:.0} ms, capture {:.0} ms ({} frames), elements {:.0} ms, settle {:.0} ms, overhead {:.0} ms ({:.0} ms/turn)",
                self.status,
                self.turns,
                self.total_ms,
                self.first_action_ms.unwrap_or(-1.0),
                self.model_ms,
                self.capture_ms,
                self.captures,
                self.elements_ms,
                self.settle_ms,
                self.overhead_ms,
                self.overhead_ms / self.turns.max(1) as f64
            )
        }
    }

    #[derive(Default)]
    struct Marks {
        start: Option<Instant>,
        first_action: Option<Instant>,
        model: Duration,
        capture: Duration,
        captures: u32,
        elements: Duration,
        settle: Duration,
    }

    fn ms(d: Duration) -> f64 {
        d.as_secs_f64() * 1000.0
    }

    /// A planner that replays `turns` with a first-token delay and a delay per line.
    pub struct SimProvider {
        turns: Vec<String>,
        calls: Mutex<usize>,
        delays: SimDelays,
        marks: Arc<Mutex<Marks>>,
    }

    impl Provider for SimProvider {
        fn name(&self) -> String {
            "sim".into()
        }
        fn stream(
            &self,
            _messages: &[Message],
            _images: &[Frame],
            _max_tokens: u32,
            on_text: &mut OnText,
        ) -> Result<Timing, String> {
            let t0 = Instant::now();
            let n = {
                let mut c = self.calls.lock().unwrap();
                *c += 1;
                *c - 1
            };
            let text = self
                .turns
                .get(n)
                .cloned()
                .unwrap_or_else(|| "done \"script ended\"\n".into());
            std::thread::sleep(self.delays.first_token);
            let mut timing = Timing {
                first_token_ms: Some(ms(t0.elapsed())),
                ..Default::default()
            };
            let mut model = Duration::ZERO;
            for (i, line) in text.lines().enumerate() {
                let s = Instant::now();
                if i > 0 {
                    std::thread::sleep(self.delays.per_line);
                }
                model += s.elapsed();
                if !on_text(&format!("{line}\n")) {
                    break;
                }
            }
            timing.total_ms = ms(t0.elapsed());
            // Only the model's own time: the callback runs commands.
            self.marks.lock().unwrap().model += self.delays.first_token + model;
            Ok(timing)
        }
    }

    /// A machine whose screen reacts to input after `reaction`, and whose
    /// `wait_change` behaves like the Windows one: it compares against a
    /// screenshot it takes when called.
    pub struct SimComputer {
        inner: FakeComputer,
        delays: SimDelays,
        marks: Arc<Mutex<Marks>>,
        /// When the screen last changed (an input's effect), if ever.
        changed_at: Option<Instant>,
        /// When each frame was captured, by sequence number.
        captured: Vec<(u64, Instant)>,
        /// Implement `settle_after` the way the Windows computer should: compare
        /// with the frame the inputs were planned on and hand back the frame
        /// taken once the screen held still. False: the trait's default.
        settle_frames: bool,
    }

    impl SimComputer {
        fn visible_change_since(&self, t: Instant) -> bool {
            self.changed_at
                .is_some_and(|c| c > t && Instant::now() >= c)
        }
    }

    impl Computer for SimComputer {
        fn frame(&mut self, max_edge: usize, quality: u8) -> Result<Frame, String> {
            let t = Instant::now();
            std::thread::sleep(self.delays.capture);
            let f = self.inner.frame(max_edge, quality);
            if let Ok(f) = &f {
                self.captured.push((f.seq, Instant::now()));
            }
            let mut m = self.marks.lock().unwrap();
            m.capture += t.elapsed();
            m.captures += 1;
            f
        }
        fn cursor(&self) -> Option<(i32, i32)> {
            self.inner.cursor()
        }
        fn elements(&mut self, frame: &Frame) -> Option<ElementTable> {
            let t = Instant::now();
            std::thread::sleep(self.delays.elements);
            let r = self.inner.elements(frame);
            self.marks.lock().unwrap().elements += t.elapsed();
            r
        }
        fn execute(
            &mut self,
            cmd: &Command,
            frame: &Frame,
            table: Option<&ElementTable>,
        ) -> Result<(), String> {
            self.marks
                .lock()
                .unwrap()
                .first_action
                .get_or_insert_with(Instant::now);
            if cmd.verb.mutating() {
                self.changed_at = Some(Instant::now() + self.delays.reaction);
            }
            self.inner.execute(cmd, frame, table)
        }
        fn inspect(
            &mut self,
            frame: &Frame,
            x: i64,
            y: i64,
            w: i64,
            h: i64,
        ) -> Result<Frame, String> {
            self.inner.inspect(frame, x, y, w, h)
        }
        fn release_all(&mut self) -> Vec<String> {
            self.inner.release_all()
        }
        fn wait_change(&mut self, timeout: Duration) -> bool {
            let t = Instant::now();
            // The base screenshot, taken now: an effect already on screen is
            // part of it and never counts as a change.
            std::thread::sleep(self.delays.capture);
            let base = Instant::now();
            let end = t + timeout;
            let mut changed = false;
            while Instant::now() < end {
                std::thread::sleep(Duration::from_millis(100));
                std::thread::sleep(self.delays.capture);
                if self.visible_change_since(base) {
                    changed = true;
                    break;
                }
            }
            self.marks.lock().unwrap().settle += t.elapsed();
            changed
        }
        // BEGIN settle_after
        fn settle_after(
            &mut self,
            before: &Frame,
            timeout: Duration,
            max_edge: usize,
            quality: u8,
        ) -> Settled {
            if !self.settle_frames {
                return Settled {
                    changed: self.wait_change(timeout),
                    frame: None,
                };
            }
            let t = Instant::now();
            let base = self
                .captured
                .iter()
                .find(|(s, _)| *s == before.seq)
                .map(|(_, at)| *at)
                .unwrap_or(t);
            let poll = Duration::from_millis(50);
            let mut changed = false;
            while t.elapsed() < timeout {
                std::thread::sleep(self.delays.capture);
                if self.visible_change_since(base) {
                    changed = true;
                    break;
                }
                std::thread::sleep(poll);
            }
            let frame = if changed {
                // One more look after a short pause: the screen held still.
                std::thread::sleep(poll);
                std::thread::sleep(self.delays.capture);
                let f = self.inner.frame(max_edge, quality).ok();
                if let Some(f) = &f {
                    self.captured.push((f.seq, Instant::now()));
                }
                f
            } else {
                None
            };
            self.marks.lock().unwrap().settle += t.elapsed();
            Settled { changed, frame }
        }
        // END settle_after
    }

    struct Quiet;
    impl Ui for Quiet {
        fn print(&self, _: &str) {}
        fn confirm(&self, _: &str, _: &str) -> bool {
            true
        }
    }

    /// A click, then typing and Return, then done: three planner turns.
    pub const SCRIPT: &[&str] = &[
        "click 640 360\n",
        "type \"hello world\"\npress return\n",
        "done \"typed it\"\n",
    ];

    /// Run `turns` once through a live (Drive) agent and time it.
    /// `settle_frames`: the computer implements `settle_after` (see [`SimComputer`]).
    pub fn run(turns: &[&str], delays: SimDelays, settle_frames: bool) -> LoopTiming {
        let marks = Arc::new(Mutex::new(Marks::default()));
        let provider = Arc::new(SimProvider {
            turns: turns.iter().map(|s| s.to_string()).collect(),
            calls: Mutex::new(0),
            delays,
            marks: marks.clone(),
        });
        let mut computer = SimComputer {
            inner: FakeComputer::default(),
            delays,
            marks: marks.clone(),
            changed_at: None,
            captured: Vec::new(),
            settle_frames,
        };
        let cfg = Config {
            mode: Mode::Drive,
            log_runs: false,
            elements: true,
            ..Default::default()
        };
        let mut agent = Agent::new(
            cfg,
            provider,
            None,
            &mut computer,
            Arc::new(Quiet),
            Signals::default(),
        );
        let start = Instant::now();
        marks.lock().unwrap().start = Some(start);
        let r = agent.run("type hello world into the search box");
        let total = start.elapsed();
        let m = marks.lock().unwrap();
        let mut t = LoopTiming {
            status: r.status,
            turns: r.turns,
            total_ms: ms(total),
            first_action_ms: m.first_action.map(|a| ms(a - start)),
            model_ms: ms(m.model),
            capture_ms: ms(m.capture),
            captures: m.captures,
            elements_ms: ms(m.elements),
            settle_ms: ms(m.settle),
            overhead_ms: 0.0,
        };
        t.overhead_ms = t.total_ms - t.model_ms - t.capture_ms;
        t
    }
}

#[cfg(test)]
mod sim_tests {
    use super::sim::*;
    use std::time::{Duration, Instant};

    /// `cargo test --release loop_timing -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn loop_timing() {
        let fast = SimDelays {
            reaction: Duration::from_millis(10),
            ..SimDelays::default()
        };
        for (label, d) in [
            ("app reacts in 80 ms", SimDelays::default()),
            ("app reacts in 10 ms", fast),
        ] {
            for settle_frames in [false, true] {
                let r = run(SCRIPT, d, settle_frames);
                println!(
                    "{label}, {}: {}",
                    if settle_frames {
                        "settle_after implemented"
                    } else {
                        "default settle_after"
                    },
                    r.report()
                );
            }
        }
        let screen = {
            let mut s = crate::image::Rgb::new(2560, 1440);
            for (i, v) in s.data.iter_mut().enumerate() {
                *v = ((i * 7) % 251) as u8 ^ ((i / 7680) as u8);
            }
            s
        };
        let t = Instant::now();
        let n = 10;
        let mut kb = 0;
        for i in 0..n {
            let f = crate::computer::make_frame(&screen, [0, 0, 2560, 1440], "0", i, 0.0, 1280, 70)
                .unwrap();
            kb = f.jpeg.len() / 1024;
        }
        println!(
            "make_frame 2560x1440 -> 1280: {:.1} ms each ({kb} KB)",
            t.elapsed().as_secs_f64() * 1000.0 / n as f64
        );
        let t = Instant::now();
        for _ in 0..n {
            std::hint::black_box(crate::image::downscale(&screen, 1280));
        }
        println!(
            "  downscale alone: {:.1} ms",
            t.elapsed().as_secs_f64() * 1000.0 / n as f64
        );
        let small = crate::image::downscale(&screen, 1280);
        let t = Instant::now();
        for _ in 0..n {
            std::hint::black_box(crate::image::encode_jpeg(&small, 70).unwrap());
        }
        println!(
            "  JPEG alone: {:.1} ms",
            t.elapsed().as_secs_f64() * 1000.0 / n as f64
        );
        let bgra = vec![128u8; 2560 * 1440 * 4];
        let t = Instant::now();
        for _ in 0..n {
            std::hint::black_box(crate::image::Rgb::from_bgra(2560, 1440, &bgra));
        }
        println!(
            "  from_bgra 2560x1440: {:.1} ms",
            t.elapsed().as_secs_f64() * 1000.0 / n as f64
        );
        let t = Instant::now();
        for _ in 0..n {
            std::hint::black_box(crate::image::thumbnail(&screen));
        }
        println!(
            "  thumbnail: {:.1} ms",
            t.elapsed().as_secs_f64() * 1000.0 / n as f64
        );
    }
}
