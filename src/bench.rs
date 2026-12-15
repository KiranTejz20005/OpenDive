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
            out.push(format!(
                "model first token: {t:.0} ms, whole reply {:.0} ms",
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
        match p.stream(&msgs, &[f], 60, &mut |_| true) {
            Ok(t) => {
                b.first_token_ms = t.first_token_ms;
                b.total_ms = Some(t.total_ms);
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
