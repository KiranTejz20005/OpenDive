//! Frames: downscale, change gating, JPEG and base64. Pure Rust, no image crate.

use std::sync::Arc;

pub const THUMB: (usize, usize) = (96, 60);

/// An 8-bit RGB image, rows top to bottom.
#[derive(Clone, Debug, Default)]
pub struct Rgb {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

impl Rgb {
    pub fn new(width: usize, height: usize) -> Self {
        Rgb {
            width,
            height,
            data: vec![0; width * height * 3],
        }
    }

    /// From BGRA rows (what GDI returns), dropping alpha.
    pub fn from_bgra(width: usize, height: usize, bgra: &[u8]) -> Self {
        // Sized once and written in place: about 5x faster than pushing
        // three bytes per pixel on a 2560x1440 screen.
        let n = (width * height).min(bgra.len() / 4);
        let mut data = vec![0u8; n * 3];
        for (d, px) in data.chunks_exact_mut(3).zip(bgra.chunks_exact(4)) {
            d[0] = px[2];
            d[1] = px[1];
            d[2] = px[0];
        }
        Rgb {
            width,
            height,
            data,
        }
    }

    pub fn pixel(&self, x: usize, y: usize) -> [u8; 3] {
        let i = (y * self.width + x) * 3;
        [self.data[i], self.data[i + 1], self.data[i + 2]]
    }

    pub fn crop(&self, x: usize, y: usize, w: usize, h: usize) -> Rgb {
        let x = x.min(self.width);
        let y = y.min(self.height);
        let w = w.min(self.width - x);
        let h = h.min(self.height - y);
        let mut out = Rgb::new(w, h);
        for row in 0..h {
            let src = ((y + row) * self.width + x) * 3;
            out.data[row * w * 3..(row + 1) * w * 3].copy_from_slice(&self.data[src..src + w * 3]);
        }
        out
    }
}

/// Size with the long edge capped at `max_edge`, aspect kept, never upscaled.
pub fn fit_size(width: usize, height: usize, max_edge: usize) -> (usize, usize) {
    let long = width.max(height);
    if long <= max_edge || long == 0 {
        return (width, height);
    }
    let s = max_edge as f64 / long as f64;
    (
        ((width as f64 * s).round() as usize).max(1),
        ((height as f64 * s).round() as usize).max(1),
    )
}

/// Area-average resize (good for downscaling screenshots: text stays legible).
///
/// Each output row first sums its source rows into one row of totals (a
/// straight add the compiler vectorizes), then each output pixel sums its
/// span of that row. The spans are worked out once per column, not per
/// pixel. Same spans and rounding as a plain per-pixel average.
pub fn resize(img: &Rgb, w: usize, h: usize) -> Rgb {
    if (w, h) == (img.width, img.height) {
        return img.clone();
    }
    let mut out = Rgb::new(w, h);
    if w == 0 || h == 0 || img.width == 0 || img.height == 0 {
        return out;
    }
    let sx = img.width as f64 / w as f64;
    let sy = img.height as f64 / h as f64;
    let span = |o: usize, s: f64, len: usize| {
        let a = ((o as f64 * s) as usize).min(len - 1);
        let b = (((o + 1) as f64 * s).ceil() as usize).clamp(a + 1, len);
        (a, b)
    };
    let xs: Vec<(usize, usize)> = (0..w).map(|ox| span(ox, sx, img.width)).collect();
    let stride = img.width * 3;
    let mut sums = vec![0u32; stride];
    for oy in 0..h {
        let (y0, y1) = span(oy, sy, img.height);
        sums.iter_mut().for_each(|v| *v = 0);
        for y in y0..y1 {
            let row = &img.data[y * stride..(y + 1) * stride];
            for (acc, v) in sums.iter_mut().zip(row) {
                *acc += *v as u32;
            }
        }
        let rows = (y1 - y0) as u32;
        let dst = &mut out.data[oy * w * 3..(oy + 1) * w * 3];
        for (o, &(x0, x1)) in dst.chunks_exact_mut(3).zip(&xs) {
            let mut acc = [0u32; 3];
            for px in sums[x0 * 3..x1 * 3].chunks_exact(3) {
                acc[0] += px[0];
                acc[1] += px[1];
                acc[2] += px[2];
            }
            let n = rows * (x1 - x0) as u32;
            o[0] = (acc[0] / n) as u8;
            o[1] = (acc[1] / n) as u8;
            o[2] = (acc[2] / n) as u8;
        }
    }
    out
}

pub fn downscale(img: &Rgb, max_edge: usize) -> Rgb {
    let (w, h) = fit_size(img.width, img.height, max_edge);
    resize(img, w, h)
}

/// A small gray thumbnail for change detection.
pub fn thumbnail(img: &Rgb) -> Vec<u8> {
    let t = resize(img, THUMB.0, THUMB.1);
    t.data
        .chunks_exact(3)
        .map(|p| ((p[0] as u32 * 299 + p[1] as u32 * 587 + p[2] as u32 * 114) / 1000) as u8)
        .collect()
}

/// Mean absolute difference of two thumbnails, 0..255. None -> 255.
pub fn diff_score(a: Option<&[u8]>, b: &[u8]) -> f64 {
    match a {
        None => 255.0,
        Some(a) if a.len() != b.len() => 255.0,
        Some(a) => {
            a.iter()
                .zip(b)
                .map(|(x, y)| (*x as i32 - *y as i32).unsigned_abs() as f64)
                .sum::<f64>()
                / b.len() as f64
        }
    }
}

/// Keep a frame when it differs enough from the last kept one, or when
/// `heartbeat_s` has passed so the model never works from a stale view.
pub struct ChangeGate {
    pub threshold: f64,
    pub heartbeat_s: f64,
    last: Option<Vec<u8>>,
    last_t: Option<f64>,
}

impl ChangeGate {
    pub fn new(threshold: f64, heartbeat_s: f64) -> Self {
        ChangeGate {
            threshold,
            heartbeat_s,
            last: None,
            last_t: None,
        }
    }

    /// (keep, changed, score)
    pub fn check(&mut self, img: &Rgb, t: f64) -> (bool, bool, f64) {
        let th = thumbnail(img);
        let score = diff_score(self.last.as_deref(), &th);
        let changed = score >= self.threshold;
        let heartbeat = self.last_t.is_none_or(|lt| t - lt >= self.heartbeat_s);
        let keep = changed || heartbeat;
        if keep {
            self.last = Some(th);
            self.last_t = Some(t);
        }
        (keep, changed, score)
    }
}

pub fn encode_jpeg(img: &Rgb, quality: u8) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let enc = jpeg_encoder::Encoder::new(&mut out, quality);
    enc.encode(
        &img.data,
        img.width as u16,
        img.height as u16,
        jpeg_encoder::ColorType::Rgb,
    )
    .map_err(|e| format!("jpeg: {e}"))?;
    Ok(out)
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = 0u32;
    let mut bits = 0;
    for ch in s.bytes().filter(|b| !b.is_ascii_whitespace()) {
        if ch == b'=' {
            break;
        }
        let v = B64.iter().position(|&c| c == ch)? as u32;
        buf = buf << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// One kept screenshot, as the model sees it.
#[derive(Clone, Debug)]
pub struct Frame {
    pub seq: u64,
    /// Seconds since the session started.
    pub t: f64,
    pub width: u32,
    pub height: u32,
    pub jpeg: Arc<Vec<u8>>,
    /// The screen rect this frame shows, in physical pixels: x, y, w, h.
    pub region: [i32; 4],
    /// Display index (0 = primary) or the captured window, for the prompt.
    pub display: String,
}

impl Frame {
    pub fn b64(&self) -> String {
        base64(&self.jpeg)
    }

    pub fn data_url(&self) -> String {
        format!("data:image/jpeg;base64,{}", self.b64())
    }

    /// Frame pixel -> screen pixel.
    pub fn to_screen(&self, x: i64, y: i64) -> (i32, i32) {
        let [rx, ry, rw, rh] = self.region;
        let sx = rx as f64 + (x as f64 + 0.5) * rw as f64 / self.width.max(1) as f64;
        let sy = ry as f64 + (y as f64 + 0.5) * rh as f64 / self.height.max(1) as f64;
        (sx.floor() as i32, sy.floor() as i32)
    }

    /// Screen pixel -> frame pixel, None when outside the frame.
    pub fn from_screen(&self, sx: i32, sy: i32) -> Option<(i64, i64)> {
        let [rx, ry, rw, rh] = self.region;
        if rw <= 0 || rh <= 0 || sx < rx || sy < ry || sx >= rx + rw || sy >= ry + rh {
            return None;
        }
        Some((
            ((sx - rx) as i64 * self.width as i64) / rw as i64,
            ((sy - ry) as i64 * self.height as i64) / rh as i64,
        ))
    }

    /// A length in frame pixels -> screen pixels (for the overlay).
    pub fn scale_len(&self, len: i64) -> i32 {
        (len as f64 * self.region[2] as f64 / self.width.max(1) as f64).round() as i32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_resize() {
        assert_eq!(fit_size(2560, 1440, 1280), (1280, 720));
        assert_eq!(fit_size(800, 600, 1280), (800, 600));
        let mut img = Rgb::new(4, 2);
        img.data
            .iter_mut()
            .enumerate()
            .for_each(|(i, v)| *v = if (i / 3) % 2 == 0 { 0 } else { 200 });
        let small = resize(&img, 2, 1);
        assert_eq!(small.data, vec![100, 100, 100, 100, 100, 100]);
        assert_eq!(img.crop(1, 0, 10, 10).width, 3);
    }

    /// The per-pixel average the fast resize replaced.
    fn resize_reference(img: &Rgb, w: usize, h: usize) -> Rgb {
        let mut out = Rgb::new(w, h);
        let sx = img.width as f64 / w as f64;
        let sy = img.height as f64 / h as f64;
        for oy in 0..h {
            let y0 = (oy as f64 * sy) as usize;
            let y1 = (((oy + 1) as f64 * sy).ceil() as usize).clamp(y0 + 1, img.height);
            for ox in 0..w {
                let x0 = (ox as f64 * sx) as usize;
                let x1 = (((ox + 1) as f64 * sx).ceil() as usize).clamp(x0 + 1, img.width);
                let mut acc = [0u32; 3];
                for y in y0..y1 {
                    for x in x0..x1 {
                        let p = img.pixel(x, y);
                        (0..3).for_each(|c| acc[c] += p[c] as u32);
                    }
                }
                let n = ((y1 - y0) * (x1 - x0)) as u32;
                let o = (oy * w + ox) * 3;
                (0..3).for_each(|c| out.data[o + c] = (acc[c] / n) as u8);
            }
        }
        out
    }

    #[test]
    fn fast_resize_matches_the_plain_average_and_bgra_converts() {
        let mut img = Rgb::new(397, 211);
        for (i, v) in img.data.iter_mut().enumerate() {
            *v = ((i * 31) % 251) as u8 ^ (i / 1191) as u8;
        }
        for (w, h) in [
            (96, 60),
            (264, 141),
            (200, 106),
            (397, 211),
            (1, 1),
            (396, 210),
        ] {
            assert_eq!(
                resize(&img, w, h).data,
                resize_reference(&img, w, h).data,
                "{w}x{h}"
            );
        }
        let bgra = [1u8, 2, 3, 255, 4, 5, 6, 255, 9];
        let rgb = Rgb::from_bgra(2, 1, &bgra);
        assert_eq!(rgb.data, vec![3, 2, 1, 6, 5, 4]);
        assert_eq!(Rgb::from_bgra(3, 1, &bgra).data.len(), 6, "short input");
    }

    #[test]
    fn change_gate_keeps_changes_and_heartbeats() {
        let a = Rgb::new(200, 100);
        let mut b = Rgb::new(200, 100);
        b.data.iter_mut().for_each(|v| *v = 255);
        let mut g = ChangeGate::new(1.5, 2.0);
        assert!(g.check(&a, 0.0).0);
        assert!(!g.check(&a, 0.5).0);
        assert!(g.check(&b, 0.6).1);
        assert!(g.check(&b, 2.7).0, "heartbeat");
    }

    #[test]
    fn jpeg_and_base64() {
        let img = Rgb::new(32, 16);
        let j = encode_jpeg(&img, 70).unwrap();
        assert_eq!(&j[..2], &[0xFF, 0xD8]);
        for s in [&b""[..], b"f", b"fo", b"foo", b"foobar", &j] {
            assert_eq!(base64_decode(&base64(s)).unwrap(), s);
        }
        assert_eq!(base64(b"foob"), "Zm9vYg==");
    }

    #[test]
    fn frame_mapping() {
        let f = Frame {
            seq: 1,
            t: 0.0,
            width: 1280,
            height: 720,
            jpeg: Arc::new(vec![]),
            region: [1920, 0, 2560, 1440],
            display: "1".into(),
        };
        assert_eq!(f.to_screen(0, 0), (1921, 1));
        assert_eq!(f.to_screen(640, 360), (1920 + 1281, 721));
        assert_eq!(f.from_screen(1920 + 1280, 720), Some((640, 360)));
        assert_eq!(f.from_screen(10, 10), None);
    }
}
