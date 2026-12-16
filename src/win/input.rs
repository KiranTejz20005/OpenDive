//! Mouse and keyboard with SendInput. Every injected event is tagged so the
//! low-level hook can tell OpenDive's input from the person's.

use std::collections::BTreeSet;
use std::thread::sleep;
use std::time::Duration;

use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL,
    MOUSEINPUT, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::SetCursorPos;

use crate::commands::Button;
use crate::keys::{is_extended, is_modifier, virtual_key};

/// dwExtraInfo on every event OpenDive injects ("FFAL").
pub const TAG: usize = 0x4646_414C;

fn send(inputs: &[INPUT]) -> Result<(), String> {
    let n = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if n as usize == inputs.len() {
        Ok(())
    } else {
        Err("input was blocked (another app may be elevated: run OpenDive as administrator to control it)".into())
    }
}

/// Largest scroll in wheel units (a hundred notches of 120).
pub const MAX_SCROLL: i32 = 12_000;

fn mouse(flags: MOUSE_EVENT_FLAGS, data: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: TAG,
            },
        },
    }
}

fn key(vk: u16, up: bool, extended: bool) -> INPUT {
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: TAG,
            },
        },
    }
}

fn unicode(unit: u16, up: bool) -> INPUT {
    let mut flags = KEYEVENTF_UNICODE;
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: unit,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: TAG,
            },
        },
    }
}

/// Characters per SendInput call when typing (the stop check runs per batch).
const TYPE_BATCH: usize = 8;

/// The key events that type one character: Enter and Tab as keys, anything
/// else as Unicode units (a surrogate pair is two).
fn push_char(ev: &mut Vec<INPUT>, ch: char) {
    match ch {
        '\n' => ev.extend([key(0x0D, false, false), key(0x0D, true, false)]),
        '\t' => ev.extend([key(0x09, false, false), key(0x09, true, false)]),
        c => {
            let mut buf = [0u16; 2];
            let units = c.encode_utf16(&mut buf);
            for &u in units.iter() {
                ev.push(unicode(u, false));
            }
            for &u in units.iter() {
                ev.push(unicode(u, true));
            }
        }
    }
}

fn buttons(b: Button) -> (MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS) {
    match b {
        Button::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        Button::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        Button::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
    }
}

/// Keys and buttons OpenDive is holding, released by `release_all`.
#[derive(Default)]
pub struct Input {
    keys: BTreeSet<String>,
    mouse: BTreeSet<String>,
}

fn vk(name: &str) -> Result<u16, String> {
    virtual_key(name).ok_or_else(|| format!("no Windows key for {name:?}"))
}

/// True while the person holds Shift, Ctrl, Alt or Win themselves: typing now
/// would turn into shortcuts.
pub fn user_holds_modifier(ours: &BTreeSet<String>) -> Option<&'static str> {
    // VK_SHIFT, VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN
    let checks: [(i32, &str, &str); 5] = [
        (0x10, "shift", "shift"),
        (0x11, "ctrl", "control"),
        (0x12, "alt", "option"),
        (0x5B, "win", "cmd"),
        (0x5C, "win", "cmd"),
    ];
    for (code, label, name) in checks {
        let down = unsafe { GetAsyncKeyState(code) } as u16 & 0x8000 != 0;
        if down && !ours.iter().any(|k| k.trim_start_matches("right") == name) {
            return Some(label);
        }
    }
    None
}

impl Input {
    fn guard(&self) -> Result<(), String> {
        match user_holds_modifier(&self.keys) {
            Some(k) => Err(format!("you are holding {k}; let go and try again")),
            None => Ok(()),
        }
    }

    pub fn move_to(&self, x: i32, y: i32) -> Result<(), String> {
        unsafe { SetCursorPos(x, y) }.map_err(|e| format!("could not move the pointer: {e}"))
    }

    pub fn click(&self, x: i32, y: i32, button: Button, count: u8) -> Result<(), String> {
        self.guard()?;
        self.move_to(x, y)?;
        sleep(Duration::from_millis(15));
        let (down, up) = buttons(button);
        for i in 0..count.max(1) {
            send(&[mouse(down, 0), mouse(up, 0)])?;
            if i + 1 < count {
                sleep(Duration::from_millis(40));
            }
        }
        Ok(())
    }

    pub fn drag(&self, from: (i32, i32), to: (i32, i32)) -> Result<(), String> {
        self.guard()?;
        self.move_to(from.0, from.1)?;
        sleep(Duration::from_millis(30));
        send(&[mouse(MOUSEEVENTF_LEFTDOWN, 0)])?;
        let steps = 16;
        for i in 1..=steps {
            let x = from.0 + (to.0 - from.0) * i / steps;
            let y = from.1 + (to.1 - from.1) * i / steps;
            let _ = self.move_to(x, y);
            sleep(Duration::from_millis(12));
        }
        send(&[mouse(MOUSEEVENTF_LEFTUP, 0)])
    }

    /// dy > 0 scrolls down about dy pixels: one wheel notch (120) is roughly
    /// 120 pixels in most apps, so the wheel delta is -dy.
    pub fn scroll(&self, x: i32, y: i32, dx: i32, dy: i32) -> Result<(), String> {
        self.move_to(x, y)?;
        sleep(Duration::from_millis(10));
        // One wheel event carries at most 1200 (ten notches); the whole
        // scroll is capped at a hundred notches so a wild number can't overflow.
        for (flags, d) in [(MOUSEEVENTF_WHEEL, -dy), (MOUSEEVENTF_HWHEEL, dx)] {
            let mut left = d.clamp(-MAX_SCROLL, MAX_SCROLL);
            while left != 0 {
                let step = left.clamp(-1200, 1200);
                send(&[mouse(flags, step)])?;
                left -= step;
                if left != 0 {
                    sleep(Duration::from_millis(15));
                }
            }
        }
        Ok(())
    }

    /// Type text, eight characters per SendInput call: one call is one
    /// uninterrupted run in the input queue, so the batch can't interleave with
    /// the person's keys, and the pause and stop check come once per batch
    /// instead of after every character (a 100-character text took ~0.5 s).
    pub fn type_text(&self, text: &str) -> Result<(), String> {
        self.guard()?;
        let chars: Vec<char> = text.chars().filter(|&c| c != '\r').collect();
        let mut ev: Vec<INPUT> = Vec::with_capacity(TYPE_BATCH * 4);
        for (i, batch) in chars.chunks(TYPE_BATCH).enumerate() {
            if super::hook::should_halt() {
                return Err("stopped while typing".into());
            }
            if i > 0 {
                sleep(Duration::from_millis(4));
            }
            ev.clear();
            for &ch in batch {
                push_char(&mut ev, ch);
            }
            send(&ev)?;
        }
        Ok(())
    }

    /// Press a combo: modifiers down in order, the key, then up in reverse.
    pub fn press(&self, keys: &[String]) -> Result<(), String> {
        self.guard()?;
        let codes: Vec<(u16, bool)> = keys
            .iter()
            .map(|k| Ok((vk(k)?, is_extended(k))))
            .collect::<Result<_, String>>()?;
        let mut ev: Vec<INPUT> = codes.iter().map(|&(c, e)| key(c, false, e)).collect();
        ev.extend(codes.iter().rev().map(|&(c, e)| key(c, true, e)));
        send(&ev)
    }

    pub fn hold_key(&mut self, name: &str) -> Result<(), String> {
        if !is_modifier(name) {
            return Err("only modifiers can be held".into());
        }
        send(&[key(vk(name)?, false, is_extended(name))])?;
        self.keys.insert(name.to_string());
        Ok(())
    }

    pub fn release_key(&mut self, name: &str) -> Result<(), String> {
        send(&[key(vk(name)?, true, is_extended(name))])?;
        self.keys.remove(name);
        Ok(())
    }

    pub fn hold_mouse(&mut self, b: Button) -> Result<(), String> {
        send(&[mouse(buttons(b).0, 0)])?;
        self.mouse.insert(format!("{b:?}"));
        Ok(())
    }

    pub fn release_mouse(&mut self, b: Button) -> Result<(), String> {
        send(&[mouse(buttons(b).1, 0)])?;
        self.mouse.remove(&format!("{b:?}"));
        Ok(())
    }

    pub fn release_all(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        for k in std::mem::take(&mut self.keys) {
            if let Ok(c) = vk(&k) {
                let _ = send(&[key(c, true, is_extended(&k))]);
            }
            out.push(k);
        }
        for b in std::mem::take(&mut self.mouse) {
            let button = match b.as_str() {
                "Right" => Button::Right,
                "Middle" => Button::Middle,
                _ => Button::Left,
            };
            let _ = send(&[mouse(buttons(button).1, 0)]);
            out.push(format!("mouse {}", b.to_lowercase()));
        }
        out
    }
}
