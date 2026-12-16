//! Screen capture on X11 (whole screen or one monitor), and the pointer position.
//!
//! One shared X connection serves capture, the pointer and window queries.
//! Pixels come from MIT-SHM (an unlinked tmpfs file handed to the server by
//! fd, read back with one `pread`) when the server offers it, else from a
//! plain GetImage. Either way the result is BGRA rows, top to bottom, the
//! shape the Windows grabber hands over, so the same thumbnail and RGB paths
//! follow.
//!
//! On a Wayland session this sees only what XWayland shows (X apps); native
//! Wayland windows read as black or are missing. See [`wayland_session`].

use std::collections::HashMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{Atom, ConnectionExt as _, ImageFormat, ImageOrder, Window};
use x11rb::rust_connection::RustConnection;

use crate::image::Rgb;

/// How the server lays out ZPixmap pixels of the root window's depth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelFormat {
    /// Bits per pixel: 32 for depth 24/32, 16 for depth 16, rarely 24.
    pub bpp: u8,
    /// Scanline padding in bits (8, 16 or 32).
    pub pad: u8,
    /// Image byte order is LSBFirst (little endian), as on every PC server.
    pub lsb_first: bool,
    /// Red, green and blue masks of the root visual.
    pub masks: [u32; 3],
}

impl PixelFormat {
    /// The usual depth-24/32 layout: little-endian 0xXXRRGGBB, i.e. BGRA bytes.
    pub const BGRA: PixelFormat = PixelFormat {
        bpp: 32,
        pad: 32,
        lsb_first: true,
        masks: [0x00ff_0000, 0x0000_ff00, 0x0000_00ff],
    };

    /// Already BGRA bytes: no conversion needed.
    pub fn is_bgra(&self) -> bool {
        self.bpp == 32 && self.lsb_first && self.masks == Self::BGRA.masks
    }

    /// Bytes per row of a `width`-pixel image.
    pub fn stride(&self, width: usize) -> usize {
        let pad = self.pad.max(8) as usize;
        (width * self.bpp as usize).div_ceil(pad) * pad / 8
    }
}

/// One channel's position and width in a pixel, from its mask.
fn channel(mask: u32) -> (u32, u32) {
    if mask == 0 {
        return (0, 0);
    }
    let shift = mask.trailing_zeros();
    let bits = (mask >> shift).trailing_ones();
    (shift, bits)
}

/// Scale a `bits`-wide channel value to 0..255.
fn widen(v: u32, bits: u32) -> u8 {
    match bits {
        0 => 0,
        8 => v as u8,
        b if b > 8 => (v >> (b - 8)) as u8,
        b => ((v * 255 + ((1 << b) - 1) / 2) / ((1 << b) - 1)) as u8,
    }
}

/// Server pixels (`fmt`) to BGRA rows in `out` (alpha 255). The usual BGRA
/// layout is a plain copy.
pub fn to_bgra(src: &[u8], width: usize, height: usize, fmt: PixelFormat, out: &mut Vec<u8>) {
    out.resize(width * height * 4, 0);
    if fmt.is_bgra() {
        let n = (width * height * 4).min(src.len());
        out[..n].copy_from_slice(&src[..n]);
        return;
    }
    let stride = fmt.stride(width);
    let bytes = (fmt.bpp as usize).div_ceil(8);
    let ch = fmt.masks.map(channel);
    for y in 0..height {
        let Some(row) = src.get(y * stride..y * stride + width * bytes) else {
            break;
        };
        let dst = &mut out[y * width * 4..(y + 1) * width * 4];
        for (px, o) in row.chunks_exact(bytes).zip(dst.chunks_exact_mut(4)) {
            let mut v = 0u32;
            for (i, b) in px.iter().enumerate() {
                if fmt.lsb_first {
                    v |= (*b as u32) << (8 * i);
                } else {
                    v = (v << 8) | *b as u32;
                }
            }
            let get = |(shift, bits): (u32, u32)| {
                if bits == 0 {
                    0
                } else {
                    widen((v >> shift) & ((1u32 << bits) - 1), bits)
                }
            };
            o[0] = get(ch[2]);
            o[1] = get(ch[1]);
            o[2] = get(ch[0]);
            o[3] = 255;
        }
    }
}

/// The process's X connection and what capture needs from its setup.
pub struct Xconn {
    pub conn: RustConnection,
    pub root: Window,
    pub screen: usize,
    pub format: PixelFormat,
    /// The server speaks MIT-SHM 1.2 (segments passed by fd).
    pub shm: bool,
    atoms: Mutex<HashMap<String, Atom>>,
}

impl Xconn {
    fn open() -> Result<Xconn, String> {
        let (conn, screen) = x11rb::connect(None).map_err(|e| {
            format!("can't reach the X display ({e}); OpenDive on Linux needs X11 or XWayland")
        })?;
        let setup = conn.setup();
        let s = &setup.roots[screen];
        let root = s.root;
        let depth = s.root_depth;
        let visual = s
            .allowed_depths
            .iter()
            .flat_map(|d| d.visuals.iter())
            .find(|v| v.visual_id == s.root_visual);
        let pf = setup.pixmap_formats.iter().find(|f| f.depth == depth);
        let format = PixelFormat {
            bpp: pf.map(|f| f.bits_per_pixel).unwrap_or(32),
            pad: pf.map(|f| f.scanline_pad).unwrap_or(32),
            lsb_first: setup.image_byte_order == ImageOrder::LSB_FIRST,
            masks: visual
                .map(|v| [v.red_mask, v.green_mask, v.blue_mask])
                .unwrap_or(PixelFormat::BGRA.masks),
        };
        // RandR replies depend on the version the client announces.
        if has_extension(&conn, x11rb::protocol::randr::X11_EXTENSION_NAME) {
            let _ = conn.randr_query_version(1, 6).map(|c| c.reply());
        }
        let shm = has_extension(&conn, shm::X11_EXTENSION_NAME)
            && conn
                .shm_query_version()
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|v| (v.major_version, v.minor_version) >= (1, 2));
        Ok(Xconn {
            conn,
            root,
            screen,
            format,
            shm,
            atoms: Mutex::new(HashMap::new()),
        })
    }

    /// An atom by name, interned once.
    pub fn atom(&self, name: &str) -> Option<Atom> {
        if let Some(a) = self.atoms.lock().ok()?.get(name) {
            return Some(*a);
        }
        let a = self
            .conn
            .intern_atom(false, name.as_bytes())
            .ok()?
            .reply()
            .ok()?
            .atom;
        self.atoms.lock().ok()?.insert(name.to_string(), a);
        Some(a)
    }

    /// The root window's current size (it changes with RandR).
    pub fn root_size(&self) -> Option<(i32, i32)> {
        let g = self.conn.get_geometry(self.root).ok()?.reply().ok()?;
        Some((g.width as i32, g.height as i32))
    }

    /// One round trip: everything sent before has been processed.
    pub fn sync(&self) {
        if let Ok(c) = self.conn.get_input_focus() {
            let _ = c.reply();
        }
    }
}

fn has_extension(conn: &RustConnection, name: &'static str) -> bool {
    conn.extension_information(name).ok().flatten().is_some()
}

static XCONN: Mutex<Option<Arc<Xconn>>> = Mutex::new(None);

/// The shared X connection, opened on first use (and again after a failure).
pub fn xconn() -> Result<Arc<Xconn>, String> {
    let mut g = XCONN.lock().map_err(|_| "X connection lock poisoned")?;
    if let Some(x) = g.as_ref() {
        return Ok(x.clone());
    }
    let x = Arc::new(Xconn::open()?);
    *g = Some(x.clone());
    Ok(x)
}

/// True on a Wayland session: capture and input reach only XWayland apps.
pub fn wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|s| s.eq_ignore_ascii_case("wayland"))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Monitor {
    pub index: usize,
    pub rect: [i32; 4],
    pub primary: bool,
}

pub fn cursor() -> Option<(i32, i32)> {
    let x = xconn().ok()?;
    let p = x.conn.query_pointer(x.root).ok()?.reply().ok()?;
    Some((p.root_x as i32, p.root_y as i32))
}

/// The monitors RandR reports; the whole screen as one when it reports none.
pub fn monitors() -> Vec<Monitor> {
    let Ok(x) = xconn() else {
        return Vec::new();
    };
    let list: Vec<Monitor> = x
        .conn
        .randr_get_monitors(x.root, true)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| {
            r.monitors
                .iter()
                .filter(|m| m.width > 0 && m.height > 0)
                .enumerate()
                .map(|(i, m)| Monitor {
                    index: i,
                    rect: [m.x as i32, m.y as i32, m.width as i32, m.height as i32],
                    primary: m.primary,
                })
                .collect()
        })
        .unwrap_or_default();
    if !list.is_empty() {
        return list;
    }
    let (w, h) = x.root_size().unwrap_or((0, 0));
    vec![Monitor {
        index: 0,
        rect: [0, 0, w, h],
        primary: true,
    }]
}

/// The monitor that holds `p`; else the primary one; else the first.
pub fn monitor_at(list: &[Monitor], p: (i32, i32)) -> Option<Monitor> {
    let inside = |m: &&Monitor| {
        let [x, y, w, h] = m.rect;
        p.0 >= x && p.1 >= y && p.0 < x + w && p.1 < y + h
    };
    list.iter()
        .find(inside)
        .or_else(|| list.iter().find(|m| m.primary))
        .or_else(|| list.first())
        .copied()
}

/// The monitor under the pointer.
pub fn current_monitor() -> Monitor {
    let list = monitors();
    monitor_at(&list, cursor().unwrap_or((0, 0))).unwrap_or(Monitor {
        index: 0,
        rect: [0, 0, 0, 0],
        primary: true,
    })
}

/// `rect` clipped to the root window; None when nothing is left.
pub fn clip(rect: [i32; 4], root: (i32, i32)) -> Option<[i32; 4]> {
    let [x, y, w, h] = rect;
    let (x0, y0) = (x.max(0), y.max(0));
    let (x1, y1) = ((x + w).min(root.0), (y + h).min(root.1));
    (x1 > x0 && y1 > y0).then_some([x0, y0, x1 - x0, y1 - y0])
}

/// A shared-memory segment: an unlinked tmpfs file the server maps by fd.
struct Segment {
    seg: shm::Seg,
    file: File,
    size: usize,
}

static SEG_COUNTER: AtomicU64 = AtomicU64::new(0);

fn shm_file(size: usize) -> std::io::Result<File> {
    let mut dirs = vec![std::path::PathBuf::from("/dev/shm")];
    if let Some(d) = std::env::var_os("XDG_RUNTIME_DIR") {
        dirs.push(d.into());
    }
    dirs.push(std::env::temp_dir());
    let mut last = std::io::Error::other("no directory for shared memory");
    for d in dirs {
        let n = SEG_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = d.join(format!(".opendive-shm-{}-{n}", std::process::id()));
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path);
        match opened {
            Ok(f) => {
                let _ = std::fs::remove_file(&path);
                f.set_len(size as u64)?;
                return Ok(f);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Reused capture state: the shared-memory segment (when the server takes
/// one) and the pixel buffers, kept between frames of a task and given back
/// by `free` between tasks.
#[derive(Default)]
pub struct Grabber {
    seg: Option<Segment>,
    /// SHM failed once: use GetImage from now on.
    no_shm: bool,
    raw: Vec<u8>,
    bgra: Vec<u8>,
}

impl Grabber {
    /// Give the segment and buffers back (the next grab makes new ones).
    pub fn free(&mut self) {
        if let Some(s) = self.seg.take()
            && let Ok(x) = xconn()
        {
            let _ = x.conn.shm_detach(s.seg);
            let _ = x.conn.flush();
        }
        self.raw = Vec::new();
        self.bgra = Vec::new();
    }

    fn ensure_seg(&mut self, x: &Xconn, size: usize) -> Result<shm::Seg, String> {
        if let Some(s) = &self.seg
            && s.size >= size
        {
            return Ok(s.seg);
        }
        if let Some(s) = self.seg.take() {
            let _ = x.conn.shm_detach(s.seg);
        }
        // Some headroom so a slightly larger window doesn't remake it.
        let size = size + size / 8;
        let file = shm_file(size).map_err(|e| format!("shared memory: {e}"))?;
        let fd: std::os::fd::OwnedFd = file
            .try_clone()
            .map_err(|e| format!("shared memory: {e}"))?
            .into();
        let seg = x.conn.generate_id().map_err(|e| format!("{e}"))?;
        x.conn
            .shm_attach_fd(seg, fd, false)
            .map_err(|e| format!("{e}"))?
            .check()
            .map_err(|e| format!("shm attach: {e:?}"))?;
        self.seg = Some(Segment { seg, file, size });
        Ok(seg)
    }

    fn grab_shm(&mut self, x: &Xconn, rect: [i32; 4]) -> Result<(), String> {
        let [rx, ry, w, h] = rect;
        let need = x.format.stride(w as usize) * h as usize;
        let seg = self.ensure_seg(x, need)?;
        x.conn
            .shm_get_image(
                x.root,
                rx as i16,
                ry as i16,
                w as u16,
                h as u16,
                !0,
                ImageFormat::Z_PIXMAP.into(),
                seg,
                0,
            )
            .map_err(|e| format!("{e}"))?
            .reply()
            .map_err(|e| format!("shm get image: {e:?}"))?;
        let file = &self.seg.as_ref().ok_or("no segment")?.file;
        let target = if x.format.is_bgra() {
            &mut self.bgra
        } else {
            &mut self.raw
        };
        target.resize(need, 0);
        file.read_exact_at(target, 0)
            .map_err(|e| format!("shared memory read: {e}"))
    }

    fn grab_plain(&mut self, x: &Xconn, rect: [i32; 4]) -> Result<(), String> {
        let [rx, ry, w, h] = rect;
        let r = x
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                x.root,
                rx as i16,
                ry as i16,
                w as u16,
                h as u16,
                !0,
            )
            .map_err(|e| format!("{e}"))?
            .reply()
            .map_err(|e| format!("could not read the screen: {e:?}"))?;
        if x.format.is_bgra() {
            self.bgra = r.data;
        } else {
            self.raw = r.data;
        }
        Ok(())
    }

    /// Copy a screen rectangle (root pixels, clipped to the screen); BGRA
    /// rows, top to bottom. Returns the pixels and the rectangle read.
    pub fn grab(&mut self, rect: [i32; 4]) -> Result<(&[u8], [i32; 4]), String> {
        let x = xconn()?;
        let root = x.root_size().ok_or("the X display went away")?;
        let rect = clip(rect, root).ok_or("empty capture rectangle")?;
        let (w, h) = (rect[2] as usize, rect[3] as usize);
        let mut done = false;
        if x.shm && !self.no_shm {
            if self.grab_shm(&x, rect).is_ok() {
                done = true;
            } else {
                // A remote display, a sandbox without /dev/shm, an odd
                // server: GetImage from now on.
                self.no_shm = true;
                if let Some(s) = self.seg.take() {
                    let _ = x.conn.shm_detach(s.seg);
                }
            }
        }
        if !done {
            self.grab_plain(&x, rect)?;
        }
        if x.format.is_bgra() {
            self.bgra.resize(w * h * 4, 0);
        } else {
            to_bgra(&self.raw, w, h, x.format, &mut self.bgra);
        }
        Ok((&self.bgra[..w * h * 4], rect))
    }

    /// Whether grabs go through shared memory.
    pub fn uses_shm(&self) -> bool {
        self.seg.is_some() && !self.no_shm
    }
}

impl Drop for Grabber {
    fn drop(&mut self) {
        if self.seg.is_some() {
            self.free();
        }
    }
}

/// BGRA rows to RGB, in one pass into one allocation.
pub fn bgra_to_rgb(bgra: &[u8], width: usize, height: usize) -> Rgb {
    let mut out = Rgb::default();
    bgra_into(&mut out, bgra, width, height);
    out
}

/// `bgra_to_rgb` into an existing image, reusing its buffer.
pub fn bgra_into(out: &mut Rgb, bgra: &[u8], width: usize, height: usize) {
    let n = width * height;
    out.width = width;
    out.height = height;
    out.data.resize(n * 3, 0);
    for (o, px) in out
        .data
        .chunks_exact_mut(3)
        .zip(bgra.chunks_exact(4).take(n))
    {
        o[0] = px[2];
        o[1] = px[1];
        o[2] = px[0];
    }
}

/// Source pixel ranges of each output cell, exactly as `image::resize` takes them.
fn cell_ranges(src: usize, out: usize) -> Vec<(usize, usize)> {
    let s = src as f64 / out as f64;
    (0..out)
        .map(|o| {
            let a = (o as f64 * s) as usize;
            let b = (((o + 1) as f64 * s).ceil() as usize).clamp(a + 1, src);
            (a.min(src - 1), b)
        })
        .collect()
}

/// `image::thumbnail` computed straight from BGRA rows with integer sums, so
/// a settling poll costs about one capture.
pub fn bgra_thumb(bgra: &[u8], width: usize, height: usize) -> Vec<u8> {
    let (tw, th) = crate::image::THUMB;
    if width == 0 || height == 0 || bgra.len() < width * height * 4 {
        return vec![0; tw * th];
    }
    if (width, height) == (tw, th) {
        return bgra
            .chunks_exact(4)
            .take(tw * th)
            .map(|p| gray(p[2] as u32, p[1] as u32, p[0] as u32))
            .collect();
    }
    let xs = cell_ranges(width, tw);
    let ys = cell_ranges(height, th);
    let mut out = Vec::with_capacity(tw * th);
    let mut acc = vec![[0u32; 3]; tw];
    for &(y0, y1) in &ys {
        acc.iter_mut().for_each(|a| *a = [0; 3]);
        for y in y0..y1 {
            let row = &bgra[y * width * 4..(y + 1) * width * 4];
            for (a, &(x0, x1)) in acc.iter_mut().zip(&xs) {
                for px in row[x0 * 4..x1 * 4].chunks_exact(4) {
                    a[0] += px[2] as u32;
                    a[1] += px[1] as u32;
                    a[2] += px[0] as u32;
                }
            }
        }
        for (a, &(x0, x1)) in acc.iter().zip(&xs) {
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            out.push(gray(a[0] / n, a[1] / n, a[2] / n));
        }
    }
    out
}

fn gray(r: u32, g: u32, b: u32) -> u8 {
    ((r * 299 + g * 587 + b * 114) / 1000) as u8
}

/// A cell of two thumbnails counts as changed above this many gray levels.
pub const CELL_DELTA: u8 = 10;

/// How far apart two thumbnails are: the mean difference and how many cells
/// moved more than `CELL_DELTA`.
pub fn thumb_delta(a: &[u8], b: &[u8]) -> (f64, usize) {
    if a.len() != b.len() || a.is_empty() {
        return (255.0, a.len().max(b.len()));
    }
    let mut sum = 0u64;
    let mut cells = 0usize;
    for (x, y) in a.iter().zip(b) {
        let d = x.abs_diff(*y);
        sum += d as u64;
        if d > CELL_DELTA {
            cells += 1;
        }
    }
    (sum as f64 / a.len() as f64, cells)
}

/// Copy a screen rectangle (clipped to the screen).
pub fn grab(rect: [i32; 4]) -> Result<(Rgb, [i32; 4]), String> {
    let mut g = Grabber::default();
    let (px, r) = g.grab(rect)?;
    Ok((bgra_to_rgb(px, r[2] as usize, r[3] as usize), r))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::thumbnail;

    fn noise(n: usize, seed: u64) -> Vec<u8> {
        let mut s = seed | 1;
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                (s >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn bgra_paths_match_the_rgb_paths() {
        for (w, h) in [(1366, 768), (97, 61), (96, 60), (1, 1)] {
            let px = noise(w * h * 4, (w * h) as u64);
            let rgb = Rgb::from_bgra(w, h, &px);
            assert_eq!(bgra_to_rgb(&px, w, h).data, rgb.data, "{w}x{h}");
            assert_eq!(bgra_thumb(&px, w, h), thumbnail(&rgb), "{w}x{h}");
        }
    }

    #[test]
    fn server_formats_convert_to_bgra() {
        // Native little-endian 32-bit: a copy.
        let src = vec![1, 2, 3, 0, 4, 5, 6, 0];
        let mut out = Vec::new();
        to_bgra(&src, 2, 1, PixelFormat::BGRA, &mut out);
        assert_eq!(out, src);

        // Big-endian 32-bit XRGB: bytes X R G B.
        let be = PixelFormat {
            lsb_first: false,
            ..PixelFormat::BGRA
        };
        to_bgra(&[0, 10, 20, 30, 0, 40, 50, 60], 2, 1, be, &mut out);
        assert_eq!(out, vec![30, 20, 10, 255, 60, 50, 40, 255]);

        // RGB565, little endian, rows padded to 32 bits (3 pixels: 6 -> 8 bytes).
        let f565 = PixelFormat {
            bpp: 16,
            pad: 32,
            lsb_first: true,
            masks: [0xf800, 0x07e0, 0x001f],
        };
        assert_eq!(f565.stride(3), 8);
        let row = [
            0xffffu16.to_le_bytes(),
            0xf800u16.to_le_bytes(),
            0x001fu16.to_le_bytes(),
        ]
        .concat();
        let mut src = row.clone();
        src.extend([9, 9]); // padding
        src.extend(&row);
        to_bgra(&src, 3, 2, f565, &mut out);
        let want_row = [255, 255, 255, 255, 0, 0, 255, 255, 255, 0, 0, 255];
        assert_eq!(out, [want_row, want_row].concat());

        // A BGR visual (blue in the high bits).
        let bgr = PixelFormat {
            masks: [0x0000_00ff, 0x0000_ff00, 0x00ff_0000],
            ..PixelFormat::BGRA
        };
        to_bgra(&[1, 2, 3, 0], 1, 1, bgr, &mut out);
        assert_eq!(out, vec![3, 2, 1, 255]);
    }

    #[test]
    fn monitors_and_clipping() {
        let list = [
            Monitor {
                index: 0,
                rect: [0, 0, 1920, 1080],
                primary: false,
            },
            Monitor {
                index: 1,
                rect: [1920, 0, 1280, 1024],
                primary: true,
            },
        ];
        assert_eq!(monitor_at(&list, (2000, 10)).unwrap().index, 1);
        assert_eq!(monitor_at(&list, (5, 5)).unwrap().index, 0);
        assert_eq!(monitor_at(&list, (-50, 5)).unwrap().index, 1);
        assert_eq!(monitor_at(&[], (0, 0)), None);
        assert_eq!(
            clip([-10, -10, 100, 50], (1920, 1080)),
            Some([0, 0, 90, 40])
        );
        assert_eq!(
            clip([1900, 1000, 100, 100], (1920, 1080)),
            Some([1900, 1000, 20, 80])
        );
        assert_eq!(clip([2000, 0, 10, 10], (1920, 1080)), None);
    }

    #[test]
    fn thumb_delta_counts_moved_cells() {
        let a = vec![100u8; 96 * 60];
        let mut b = a.clone();
        b[1] = 130;
        b[2] = 60;
        let (mean, cells) = thumb_delta(&a, &b);
        assert_eq!(cells, 2);
        assert!((mean - 70.0 / (96.0 * 60.0)).abs() < 1e-9);
    }
}
