//! Synthetic mouse and keyboard through XTEST.
//!
//! Key names (`cmd`, `control`, `return`, ...) become keysyms, then keycodes
//! through the server's current keyboard map. Text is typed key by key: each
//! character's keysym is looked up in the map (with Shift for the second
//! level); a character the layout lacks is bound for the moment to a spare
//! keycode (one with no symbols), typed, and the spare is cleared again
//! afterwards, the way xdotool does it.
//!
//! XTEST events carry no tag, so the takeover listener can't tell them from
//! the person's by looking at them. [`INJECTING`] is true while OpenDive is
//! sending input (until the server has processed it), and
//! [`injected_within`] covers events the listener reads a little later.

use std::collections::BTreeSet;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ConnectionExt as _, KEY_PRESS_EVENT,
    KEY_RELEASE_EVENT, KeyButMask, MOTION_NOTIFY_EVENT,
};
use x11rb::protocol::xtest::ConnectionExt as _;

use super::capture::{Xconn, xconn};
use crate::commands::Button;
use crate::keys::{is_modifier, sideless};

/// True while OpenDive sends synthetic input, until the server has processed
/// it. The global key listener should ignore key and button events seen
/// while this is set (and shortly after, see [`injected_within`]).
pub static INJECTING: AtomicBool = AtomicBool::new(false);
/// When the last injection finished, in ms since [`epoch`].
static LAST_INJECT_MS: AtomicU64 = AtomicU64::new(0);

fn epoch() -> Instant {
    static E: OnceLock<Instant> = OnceLock::new();
    *E.get_or_init(Instant::now)
}

/// True while injecting or within `ms` after the last injection ended: the
/// window in which an X event the listener reads may still be OpenDive's own.
pub fn injected_within(ms: u64) -> bool {
    if INJECTING.load(Ordering::SeqCst) {
        return true;
    }
    let last = LAST_INJECT_MS.load(Ordering::SeqCst);
    last != 0 && (epoch().elapsed().as_millis() as u64).saturating_sub(last) <= ms
}

/// Marks a stretch of injection; on drop waits for the server to process
/// what was sent, then clears [`INJECTING`].
struct Injecting<'a>(&'a Xconn);

impl<'a> Injecting<'a> {
    fn new(x: &'a Xconn) -> Self {
        let _ = epoch();
        INJECTING.store(true, Ordering::SeqCst);
        Injecting(x)
    }
}

impl Drop for Injecting<'_> {
    fn drop(&mut self) {
        let _ = self.0.conn.flush();
        self.0.sync();
        LAST_INJECT_MS.store(
            (epoch().elapsed().as_millis() as u64).max(1),
            Ordering::SeqCst,
        );
        INJECTING.store(false, Ordering::SeqCst);
    }
}

/// No symbol.
const NO_SYMBOL: u32 = 0;
const XK_SHIFT_L: u32 = 0xffe1;

/// Keysyms for a canonical key name (keys.rs), best first.
pub fn keysyms_for(name: &str) -> Vec<u32> {
    let v: &[u32] = match name {
        "return" => &[0xff0d],
        "tab" => &[0xff09],
        "space" => &[0x20],
        "backspace" => &[0xff08],
        "escape" => &[0xff1b],
        "forwarddelete" => &[0xffff],
        "home" => &[0xff50],
        "end" => &[0xff57],
        "pageup" => &[0xff55],
        "pagedown" => &[0xff56],
        "left" => &[0xff51],
        "up" => &[0xff52],
        "right" => &[0xff53],
        "down" => &[0xff54],
        "help" => &[0xff6a],
        "capslock" => &[0xffe5],
        "insert" => &[0xff63],
        "printscreen" => &[0xff61],
        "volumeup" => &[0x1008_ff13],
        "volumedown" => &[0x1008_ff11],
        "mute" => &[0x1008_ff12],
        "apps" => &[0xff67],
        "cmd" => &[0xffeb, 0xffec, 0xffe7],
        "rightcmd" => &[0xffec, 0xffeb],
        "shift" => &[0xffe1, 0xffe2],
        "rightshift" => &[0xffe2, 0xffe1],
        "control" => &[0xffe3, 0xffe4],
        "rightcontrol" => &[0xffe4, 0xffe3],
        "option" => &[0xffe9, 0xffe7, 0xffea],
        // Right Alt is AltGr (ISO_Level3_Shift) on many layouts.
        "rightoption" => &[0xffea, 0xfe03, 0xffe9],
        k if k.len() >= 2 && k.starts_with('f') => {
            return match k[1..].parse::<u32>() {
                Ok(n) if (1..=35).contains(&n) => vec![0xffbe + n - 1],
                _ => Vec::new(),
            };
        }
        k => {
            let mut it = k.chars();
            return match (it.next(), it.next()) {
                (Some(c), None) => char_keysyms(c).into_iter().flatten().collect(),
                _ => Vec::new(),
            };
        }
    };
    v.to_vec()
}

/// The keysyms that type `c`: the legacy Latin-1 one (equal to the code
/// point) and the Unicode one (0x01000000 + code point). None for control
/// characters other than newline and tab.
pub fn char_keysyms(c: char) -> [Option<u32>; 2] {
    let cp = c as u32;
    match c {
        '\n' => [Some(0xff0d), None],
        '\t' => [Some(0xff09), None],
        _ if c.is_control() => [None, None],
        _ if (0x20..=0x7e).contains(&cp) || (0xa0..=0xff).contains(&cp) => {
            [Some(cp), Some(0x0100_0000 | cp)]
        }
        _ => [Some(0x0100_0000 | cp), None],
    }
}

/// The core keyboard map: `per` keysyms for each keycode from `min`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Keymap {
    pub min: u8,
    pub per: usize,
    pub syms: Vec<u32>,
}

impl Keymap {
    pub fn max(&self) -> u8 {
        if self.per == 0 {
            return self.min;
        }
        (self.min as usize + self.syms.len() / self.per)
            .saturating_sub(1)
            .min(255) as u8
    }

    fn at(&self, code: u8, level: usize) -> u32 {
        if level >= self.per || code < self.min {
            return NO_SYMBOL;
        }
        self.syms
            .get((code - self.min) as usize * self.per + level)
            .copied()
            .unwrap_or(NO_SYMBOL)
    }

    fn codes(&self) -> impl Iterator<Item = u8> + '_ {
        self.min..=self.max()
    }

    /// The keycode for `ks` and whether Shift is needed: the first level
    /// anywhere first, then the second. A letter listed only in lower case
    /// counts as having its upper case on the second level (the core rule).
    pub fn find(&self, ks: u32) -> Option<(u8, bool)> {
        if ks == NO_SYMBOL || self.per == 0 {
            return None;
        }
        if let Some(c) = self.codes().find(|&c| self.at(c, 0) == ks) {
            return Some((c, false));
        }
        if let Some(c) = self.codes().find(|&c| self.at(c, 1) == ks) {
            return Some((c, true));
        }
        let lower = lower_latin(ks)?;
        self.codes()
            .find(|&c| self.at(c, 0) == lower && self.at(c, 1) == NO_SYMBOL)
            .map(|c| (c, true))
    }

    /// The first of `syms` found.
    pub fn find_any(&self, syms: &[u32]) -> Option<(u8, bool)> {
        syms.iter().find_map(|&k| self.find(k))
    }

    /// Keycodes with no symbols at all: free to bind for a moment.
    pub fn spares(&self) -> Vec<u8> {
        self.codes()
            .filter(|&c| (0..self.per).all(|l| self.at(c, l) == NO_SYMBOL))
            .collect()
    }
}

/// The lower-case keysym of an upper-case Latin letter keysym.
fn lower_latin(ks: u32) -> Option<u32> {
    match ks {
        0x41..=0x5a => Some(ks + 0x20),
        0xc0..=0xde if ks != 0xd7 => Some(ks + 0x20),
        _ => None,
    }
}

/// How one character or key gets typed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Hit {
    /// This keycode, with Shift when true.
    Code(u8, bool),
    /// The layout lacks it: bind this keysym to a spare keycode.
    Missing(u32),
}

/// How to type `c` with `map`; None for characters that are skipped.
/// With Caps Lock on, a cased letter's Shift is flipped.
pub fn hit_for_char(map: &Keymap, c: char, caps_lock: bool) -> Option<Hit> {
    let syms = char_keysyms(c);
    let first = syms[0]?;
    match syms.iter().flatten().find_map(|&k| map.find(k)) {
        Some((code, shift)) => {
            let cased = c.is_lowercase() || c.is_uppercase();
            Some(Hit::Code(code, shift ^ (caps_lock && cased)))
        }
        None => Some(Hit::Missing(first)),
    }
}

fn button_code(b: Button) -> u8 {
    match b {
        Button::Left => 1,
        Button::Middle => 2,
        Button::Right => 3,
    }
}

/// Characters typed per round trip (the stop check runs per batch).
const TYPE_BATCH: usize = 8;
/// Largest scroll in wheel notches.
pub const MAX_NOTCHES: i32 = 100;
/// Pause after rebinding a spare keycode, so apps read the new map first.
const REMAP_PAUSE: Duration = Duration::from_millis(30);

/// Wheel notches for a scroll of `d` pixels (one notch is about 120 pixels,
/// as on Windows), at least one for any nonzero scroll, capped.
pub fn notches(d: i32) -> i32 {
    if d == 0 {
        return 0;
    }
    let n = ((d.unsigned_abs() + 60) / 120).max(1) as i32;
    n.min(MAX_NOTCHES) * d.signum()
}

/// The modifier the person holds that OpenDive doesn't, from a core state mask.
pub fn foreign_modifier(mask: u16, ours: &BTreeSet<String>) -> Option<&'static str> {
    let checks: [(u16, &str, &str); 4] = [
        (u16::from(KeyButMask::SHIFT), "shift", "shift"),
        (u16::from(KeyButMask::CONTROL), "ctrl", "control"),
        (u16::from(KeyButMask::MOD1), "alt", "option"),
        (u16::from(KeyButMask::MOD4), "super", "cmd"),
    ];
    checks
        .iter()
        .find(|(bit, _, name)| mask & bit != 0 && !ours.iter().any(|k| sideless(k) == *name))
        .map(|(_, label, _)| *label)
}

/// Keys and buttons OpenDive is holding, released by `release_all`, and the
/// spare keycodes bound while typing.
#[derive(Default)]
pub struct Input {
    keys: BTreeSet<String>,
    mouse: BTreeSet<String>,
    /// Spare keycodes currently bound, with their keysym.
    bound: Vec<(u8, u32)>,
}

impl Input {
    fn x() -> Result<std::sync::Arc<Xconn>, String> {
        xconn()
    }

    fn keymap(x: &Xconn) -> Result<Keymap, String> {
        let setup = x.conn.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let r = x
            .conn
            .get_keyboard_mapping(min, max - min + 1)
            .map_err(|e| format!("{e}"))?
            .reply()
            .map_err(|e| format!("keyboard map: {e:?}"))?;
        Ok(Keymap {
            min,
            per: r.keysyms_per_keycode as usize,
            syms: r.keysyms,
        })
    }

    fn state(x: &Xconn) -> u16 {
        x.conn
            .query_pointer(x.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|p| u16::from(p.mask))
            .unwrap_or(0)
    }

    fn guard(&self, x: &Xconn) -> Result<(), String> {
        match foreign_modifier(Self::state(x), &self.keys) {
            Some(k) => Err(format!("you are holding {k}; let go and try again")),
            None => Ok(()),
        }
    }

    fn fake(x: &Xconn, kind: u8, detail: u8, px: i32, py: i32) -> Result<(), String> {
        x.conn
            .xtest_fake_input(
                kind,
                detail,
                0,
                x.root,
                px.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                py.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                0,
            )
            .map(|_| ())
            .map_err(|e| format!("input was blocked: {e}"))
    }

    fn key(x: &Xconn, code: u8, down: bool) -> Result<(), String> {
        let kind = if down {
            KEY_PRESS_EVENT
        } else {
            KEY_RELEASE_EVENT
        };
        Self::fake(x, kind, code, 0, 0)
    }

    fn button(x: &Xconn, b: u8, down: bool) -> Result<(), String> {
        let kind = if down {
            BUTTON_PRESS_EVENT
        } else {
            BUTTON_RELEASE_EVENT
        };
        Self::fake(x, kind, b, 0, 0)
    }

    fn motion(x: &Xconn, px: i32, py: i32) -> Result<(), String> {
        Self::fake(x, MOTION_NOTIFY_EVENT, 0, px, py)
    }

    pub fn move_to(&self, px: i32, py: i32) -> Result<(), String> {
        let x = Self::x()?;
        let _g = Injecting::new(&x);
        Self::motion(&x, px, py)
    }

    pub fn click(&self, px: i32, py: i32, button: Button, count: u8) -> Result<(), String> {
        let x = Self::x()?;
        self.guard(&x)?;
        let _g = Injecting::new(&x);
        Self::motion(&x, px, py)?;
        let _ = x.conn.flush();
        sleep(Duration::from_millis(15));
        let b = button_code(button);
        for i in 0..count.max(1) {
            Self::button(&x, b, true)?;
            Self::button(&x, b, false)?;
            let _ = x.conn.flush();
            if i + 1 < count {
                sleep(Duration::from_millis(40));
            }
        }
        Ok(())
    }

    pub fn drag(&self, from: (i32, i32), to: (i32, i32)) -> Result<(), String> {
        let x = Self::x()?;
        self.guard(&x)?;
        let _g = Injecting::new(&x);
        Self::motion(&x, from.0, from.1)?;
        let _ = x.conn.flush();
        sleep(Duration::from_millis(30));
        Self::button(&x, 1, true)?;
        let steps = 16;
        for i in 1..=steps {
            let px = from.0 + (to.0 - from.0) * i / steps;
            let py = from.1 + (to.1 - from.1) * i / steps;
            let _ = Self::motion(&x, px, py);
            let _ = x.conn.flush();
            sleep(Duration::from_millis(12));
        }
        Self::button(&x, 1, false)
    }

    /// dy > 0 scrolls down about dy pixels (wheel buttons 4 up, 5 down, 6
    /// left, 7 right; one click per notch).
    pub fn scroll(&self, px: i32, py: i32, dx: i32, dy: i32) -> Result<(), String> {
        let x = Self::x()?;
        let _g = Injecting::new(&x);
        Self::motion(&x, px, py)?;
        let _ = x.conn.flush();
        sleep(Duration::from_millis(10));
        for (n, neg, pos) in [(notches(dy), 4u8, 5u8), (notches(dx), 6, 7)] {
            let b = if n < 0 { neg } else { pos };
            for i in 0..n.abs() {
                Self::button(&x, b, true)?;
                Self::button(&x, b, false)?;
                if i % 10 == 9 {
                    let _ = x.conn.flush();
                    sleep(Duration::from_millis(15));
                }
            }
        }
        Ok(())
    }

    /// Bind each of `syms` to a spare keycode (reusing a binding already in
    /// place) and return the keycodes. Waits briefly after a change so apps
    /// see the new map before the key arrives.
    fn bind(&mut self, x: &Xconn, map: &Keymap, syms: &[u32]) -> Result<Vec<u8>, String> {
        let spares = map.spares();
        let mut out = Vec::with_capacity(syms.len());
        let mut changed = false;
        for &ks in syms {
            if let Some(&(code, _)) = self.bound.iter().find(|(_, k)| *k == ks) {
                out.push(code);
                continue;
            }
            // A spare not bound yet, else the oldest binding not needed now.
            let free = spares
                .iter()
                .rev()
                .copied()
                .find(|c| !self.bound.iter().any(|(b, _)| b == c));
            let code = match free {
                Some(c) => c,
                None => {
                    let pos = self
                        .bound
                        .iter()
                        .position(|(c, k)| !syms.contains(k) && !out.contains(c))
                        .ok_or("this keyboard layout has no free key to type that character")?;
                    self.bound.remove(pos).0
                }
            };
            let mut row = vec![NO_SYMBOL; map.per.max(2)];
            row[0] = ks;
            row[1] = ks;
            x.conn
                .change_keyboard_mapping(1, code, row.len() as u8, &row)
                .map_err(|e| format!("{e}"))?;
            self.bound.push((code, ks));
            out.push(code);
            changed = true;
        }
        if changed {
            x.sync();
            sleep(REMAP_PAUSE);
        }
        Ok(out)
    }

    /// Clear the spare keycodes bound while typing.
    fn unbind(&mut self, x: &Xconn) {
        if self.bound.is_empty() {
            return;
        }
        // Let apps handle the keys typed with them first.
        x.sync();
        sleep(REMAP_PAUSE);
        let per = Self::keymap(x).map(|m| m.per).unwrap_or(2).max(2);
        for (code, _) in std::mem::take(&mut self.bound) {
            let row = vec![NO_SYMBOL; per];
            let _ = x.conn.change_keyboard_mapping(1, code, per as u8, &row);
        }
        let _ = x.conn.flush();
    }

    /// Press and release one keycode, with Shift around it when asked.
    fn tap(x: &Xconn, code: u8, shift: Option<u8>) -> Result<(), String> {
        if let Some(s) = shift {
            Self::key(x, s, true)?;
        }
        Self::key(x, code, true)?;
        Self::key(x, code, false)?;
        if let Some(s) = shift {
            Self::key(x, s, false)?;
        }
        Ok(())
    }

    /// Type text, eight characters per round trip; the stop check runs per batch.
    pub fn type_text(&mut self, text: &str) -> Result<(), String> {
        let x = Self::x()?;
        self.guard(&x)?;
        let map = Self::keymap(&x)?;
        let shift = map.find(XK_SHIFT_L).map(|(c, _)| c);
        let caps = Self::state(&x) & u16::from(KeyButMask::LOCK) != 0;
        let hits: Vec<Hit> = text
            .chars()
            .filter_map(|c| hit_for_char(&map, c, caps))
            .collect();
        let _g = Injecting::new(&x);
        let r = self.type_hits(&x, &map, shift, &hits);
        self.unbind(&x);
        r
    }

    fn type_hits(
        &mut self,
        x: &Xconn,
        map: &Keymap,
        shift: Option<u8>,
        hits: &[Hit],
    ) -> Result<(), String> {
        let spare_count = map.spares().len().max(1);
        let mut i = 0;
        let mut first = true;
        while i < hits.len() {
            if super::hotkey::should_halt() {
                return Err("stopped while typing".into());
            }
            if !first {
                sleep(Duration::from_millis(4));
            }
            first = false;
            // A batch, cut short when it needs more spare keys than there are.
            let mut end = (i + TYPE_BATCH).min(hits.len());
            let mut missing: Vec<u32> = Vec::new();
            for (j, h) in hits[i..end].iter().enumerate() {
                if let Hit::Missing(k) = h
                    && !missing.contains(k)
                {
                    if missing.len() == spare_count {
                        end = i + j;
                        break;
                    }
                    missing.push(*k);
                }
            }
            let codes = self.bind(x, map, &missing)?;
            for h in &hits[i..end] {
                match *h {
                    Hit::Code(code, needs_shift) => {
                        let s = if needs_shift {
                            Some(shift.ok_or("no Shift key in the keyboard map")?)
                        } else {
                            None
                        };
                        Self::tap(x, code, s)?;
                    }
                    Hit::Missing(k) => {
                        let at = missing.iter().position(|m| *m == k).unwrap_or(0);
                        Self::tap(x, codes[at], None)?;
                    }
                }
            }
            let _ = x.conn.flush();
            x.sync();
            i = end;
        }
        Ok(())
    }

    /// The keycode for a key name and whether it needs Shift (a key name for
    /// a second-level symbol, like `+` on a US layout).
    fn resolve(&mut self, x: &Xconn, map: &Keymap, name: &str) -> Result<(u8, bool), String> {
        let syms = keysyms_for(name);
        if syms.is_empty() {
            return Err(format!("no X key for {name:?}"));
        }
        if let Some(hit) = map.find_any(&syms) {
            return Ok(hit);
        }
        if is_modifier(name) {
            return Err(format!("the keyboard map has no {name} key"));
        }
        let code = self.bind(x, map, &syms[..1])?[0];
        Ok((code, false))
    }

    /// Press a combo: keys down in order, then up in reverse.
    pub fn press(&mut self, keys: &[String]) -> Result<(), String> {
        let x = Self::x()?;
        self.guard(&x)?;
        let map = Self::keymap(&x)?;
        let has_shift = keys.iter().any(|k| sideless(k) == "shift");
        let shift = map.find(XK_SHIFT_L).map(|(c, _)| c);
        let mut codes: Vec<u8> = Vec::new();
        let r = (|| {
            for k in keys {
                let (code, needs_shift) = self.resolve(&x, &map, k)?;
                if needs_shift
                    && !has_shift
                    && let Some(s) = shift
                    && !codes.contains(&s)
                {
                    codes.push(s);
                }
                codes.push(code);
            }
            Ok::<(), String>(())
        })();
        if let Err(e) = r {
            self.unbind(&x);
            return Err(e);
        }
        let g = Injecting::new(&x);
        let mut r = Ok(());
        for &c in &codes {
            r = r.and(Self::key(&x, c, true));
        }
        for &c in codes.iter().rev() {
            let _ = Self::key(&x, c, false);
        }
        drop(g);
        self.unbind(&x);
        r
    }

    pub fn hold_key(&mut self, name: &str) -> Result<(), String> {
        if !is_modifier(name) {
            return Err("only modifiers can be held".into());
        }
        let x = Self::x()?;
        let map = Self::keymap(&x)?;
        let (code, _) = self.resolve(&x, &map, name)?;
        let _g = Injecting::new(&x);
        Self::key(&x, code, true)?;
        self.keys.insert(name.to_string());
        Ok(())
    }

    pub fn release_key(&mut self, name: &str) -> Result<(), String> {
        let x = Self::x()?;
        let map = Self::keymap(&x)?;
        let (code, _) = self.resolve(&x, &map, name)?;
        let _g = Injecting::new(&x);
        Self::key(&x, code, false)?;
        self.keys.remove(name);
        Ok(())
    }

    pub fn hold_mouse(&mut self, b: Button) -> Result<(), String> {
        let x = Self::x()?;
        let _g = Injecting::new(&x);
        Self::button(&x, button_code(b), true)?;
        self.mouse.insert(format!("{b:?}"));
        Ok(())
    }

    pub fn release_mouse(&mut self, b: Button) -> Result<(), String> {
        let x = Self::x()?;
        let _g = Injecting::new(&x);
        Self::button(&x, button_code(b), false)?;
        self.mouse.remove(&format!("{b:?}"));
        Ok(())
    }

    pub fn release_all(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        let Ok(x) = Self::x() else {
            out.extend(std::mem::take(&mut self.keys));
            out.extend(
                std::mem::take(&mut self.mouse)
                    .into_iter()
                    .map(|b| format!("mouse {}", b.to_lowercase())),
            );
            return out;
        };
        let map = Self::keymap(&x).unwrap_or_default();
        {
            let _g = Injecting::new(&x);
            for k in std::mem::take(&mut self.keys) {
                if let Some((code, _)) = map.find_any(&keysyms_for(&k)) {
                    let _ = Self::key(&x, code, false);
                }
                out.push(k);
            }
            for b in std::mem::take(&mut self.mouse) {
                let button = match b.as_str() {
                    "Right" => Button::Right,
                    "Middle" => Button::Middle,
                    _ => Button::Left,
                };
                let _ = Self::button(&x, button_code(button), false);
                out.push(format!("mouse {}", b.to_lowercase()));
            }
        }
        self.unbind(&x);
        out
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        if !self.bound.is_empty()
            && let Ok(x) = xconn()
        {
            self.unbind(&x);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small US-like map from keycode 10, two levels.
    fn us() -> Keymap {
        let rows: &[[u32; 2]] = &[
            [0x31, 0x21],     // 10: 1 !
            [0x61, 0x41],     // 11: a A
            [0x62, 0],        // 12: b (upper case by the core rule)
            [0x3d, 0x2b],     // 13: = +
            [0, 0],           // 14: spare
            [0xffe1, 0],      // 15: Shift_L
            [0xff0d, 0],      // 16: Return
            [0x20, 0],        // 17: space
            [0xffeb, 0],      // 18: Super_L
            [0xffe9, 0xffe7], // 19: Alt_L Meta_L
            [0xffbe, 0],      // 20: F1
            [0xe9, 0xc9],     // 21: é É
            [0, 0],           // 22: spare
        ];
        Keymap {
            min: 10,
            per: 2,
            syms: rows.iter().flatten().copied().collect(),
        }
    }

    #[test]
    fn key_names_map_to_keysyms() {
        assert_eq!(keysyms_for("return"), vec![0xff0d]);
        assert_eq!(keysyms_for("cmd")[0], 0xffeb); // Super_L
        assert_eq!(keysyms_for("option")[0], 0xffe9); // Alt_L
        assert_eq!(keysyms_for("control")[0], 0xffe3);
        assert_eq!(keysyms_for("forwarddelete"), vec![0xffff]);
        assert_eq!(keysyms_for("pageup"), vec![0xff55]);
        assert_eq!(keysyms_for("f1"), vec![0xffbe]);
        assert_eq!(keysyms_for("f12"), vec![0xffc9]);
        assert_eq!(keysyms_for("a")[0], 0x61);
        assert_eq!(keysyms_for("7")[0], 0x37);
        assert_eq!(keysyms_for(";")[0], 0x3b);
        assert!(keysyms_for("f").contains(&0x66));
        assert!(keysyms_for("hyper").is_empty());
        for k in crate::keys::KEYS {
            assert!(!keysyms_for(k).is_empty(), "{k}");
        }
    }

    #[test]
    fn keymap_lookup_levels_and_spares() {
        let m = us();
        assert_eq!(m.max(), 22);
        assert_eq!(m.find(0x61), Some((11, false)));
        assert_eq!(m.find(0x41), Some((11, true)));
        assert_eq!(m.find(0x42), Some((12, true))); // B from [b, NoSymbol]
        assert_eq!(m.find(0x2b), Some((13, true)));
        assert_eq!(m.find(0x7a), None);
        assert_eq!(m.find_any(&keysyms_for("option")), Some((19, false)));
        assert_eq!(m.find_any(&keysyms_for("cmd")), Some((18, false)));
        assert_eq!(m.spares(), vec![14, 22]);
    }

    #[test]
    fn typing_plans_shift_caps_and_missing_characters() {
        let m = us();
        assert_eq!(hit_for_char(&m, 'a', false), Some(Hit::Code(11, false)));
        assert_eq!(hit_for_char(&m, 'A', false), Some(Hit::Code(11, true)));
        assert_eq!(hit_for_char(&m, '!', false), Some(Hit::Code(10, true)));
        assert_eq!(hit_for_char(&m, '\n', false), Some(Hit::Code(16, false)));
        assert_eq!(hit_for_char(&m, ' ', false), Some(Hit::Code(17, false)));
        assert_eq!(hit_for_char(&m, 'É', false), Some(Hit::Code(21, true)));
        // Caps Lock flips letters, not symbols.
        assert_eq!(hit_for_char(&m, 'a', true), Some(Hit::Code(11, true)));
        assert_eq!(hit_for_char(&m, 'A', true), Some(Hit::Code(11, false)));
        assert_eq!(hit_for_char(&m, '!', true), Some(Hit::Code(10, true)));
        // Not in the layout: a Latin-1 keysym, or a Unicode one.
        assert_eq!(hit_for_char(&m, 'z', false), Some(Hit::Missing(0x7a)));
        assert_eq!(
            hit_for_char(&m, '€', false),
            Some(Hit::Missing(0x0100_20ac))
        );
        assert_eq!(
            hit_for_char(&m, '😀', false),
            Some(Hit::Missing(0x0101_f600))
        );
        assert_eq!(hit_for_char(&m, '\r', false), None);
        // A layout that lists a Latin-1 character by its Unicode keysym.
        let mut u = us();
        u.syms[2 * 2] = 0x0100_00fc; // keycode 12: ü
        assert_eq!(hit_for_char(&u, 'ü', false), Some(Hit::Code(12, false)));
    }

    #[test]
    fn wheel_notches_and_modifier_guard() {
        assert_eq!(notches(0), 0);
        assert_eq!(notches(10), 1);
        assert_eq!(notches(-10), -1);
        assert_eq!(notches(240), 2);
        assert_eq!(notches(300), 3);
        assert_eq!(notches(-1_000_000), -MAX_NOTCHES);
        let none = BTreeSet::new();
        assert_eq!(foreign_modifier(0, &none), None);
        assert_eq!(foreign_modifier(0x0002, &none), None); // Caps Lock
        assert_eq!(foreign_modifier(0x0010, &none), None); // Num Lock (Mod2)
        assert_eq!(foreign_modifier(0x0004, &none), Some("ctrl"));
        assert_eq!(foreign_modifier(0x0040, &none), Some("super"));
        let ours: BTreeSet<String> = ["rightshift".to_string()].into();
        assert_eq!(foreign_modifier(0x0001, &ours), None);
        assert_eq!(foreign_modifier(0x0009, &ours), Some("alt"));
    }

    #[test]
    fn injection_window() {
        INJECTING.store(true, Ordering::SeqCst);
        assert!(injected_within(0));
        INJECTING.store(false, Ordering::SeqCst);
    }
}
