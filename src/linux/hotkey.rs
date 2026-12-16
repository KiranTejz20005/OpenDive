//! Global keys: hold Ctrl+Space to talk, Esc twice to stop, takeover detection.
//!
//! X11 has no low-level hooks, so this listens with the RECORD extension on
//! connections of its own: every key press and release and every mouse
//! button reaches it, whichever window has the focus. RECORD only watches,
//! so Ctrl+Space is also grabbed on the root window to keep the space out of
//! the focused app while the person talks.
//!
//! OpenDive's own synthetic input (XTEST) is recorded too and cannot be told
//! apart by the event itself: it is recognised by `input::injected_within`,
//! true while it is being sent and for a short grace after, for events still
//! in flight when the sending ends.
//!
//! Under a pure Wayland session there is no X server to listen to, and
//! XWayland only sees input that goes to X11 windows.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::record::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, ConnectionExt as _, GrabMode, ModMask};

use crate::brain::Signals;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookEvent {
    TalkDown,
    TalkUp,
    Stop,
}

struct State {
    signals: Signals,
    events: Sender<HookEvent>,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();
/// Set while a task runs: only then does the person's input interrupt.
pub static AGENT_ACTIVE: AtomicBool = AtomicBool::new(false);
/// True while the global key listener runs. Without it Esc twice can't stop
/// the agent.
pub static HOOK_ALIVE: AtomicBool = AtomicBool::new(false);

/// Two Esc presses closer than this stop the task.
pub const ESC_TWICE_MS: u32 = 600;
/// Input recorded this soon after OpenDive stopped injecting is still its own.
const INJECT_GRACE_MS: u64 = 250;

/// True once Esc twice or a takeover should halt what the agent is doing,
/// for loops that run a while (typing a long text).
pub fn should_halt() -> bool {
    AGENT_ACTIVE.load(Ordering::SeqCst)
        && STATE
            .get()
            .and_then(|s| {
                s.lock()
                    .ok()
                    .map(|s| s.signals.stopped() || s.signals.taken_over())
            })
            .unwrap_or(false)
}

fn emit(ev: HookEvent) {
    if let Some(s) = STATE.get()
        && let Ok(s) = s.lock()
    {
        if ev == HookEvent::Stop {
            s.signals.request_stop();
        }
        let _ = s.events.send(ev);
    }
}

fn interrupt() {
    if AGENT_ACTIVE.load(Ordering::SeqCst)
        && let Some(s) = STATE.get()
        && let Ok(s) = s.lock()
    {
        s.signals.interrupted.store(true, Ordering::SeqCst);
    }
}

// ---- Telling our own input from the person's ----

/// OpenDive's own XTEST input: being sent now, or recorded just after.
fn is_ours() -> bool {
    super::input::injected_within(INJECT_GRACE_MS)
}

// ---- The key logic, free of X so it can be tested ----

/// The keycodes that matter, read from the keyboard map.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Keys {
    pub esc: Vec<u8>,
    pub space: Vec<u8>,
    pub ctrl: Vec<u8>,
}

/// One recorded input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Input {
    KeyDown { code: u8, time: u32 },
    KeyUp { code: u8 },
    Button { button: u8 },
}

/// What the listener should do about an input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    Event(HookEvent),
    Interrupt,
}

/// Ctrl state, push to talk and the Esc-twice timer.
#[derive(Debug, Default)]
pub(crate) struct Tracker {
    ctrl_held: Vec<u8>,
    esc_held: bool,
    talking: bool,
    last_esc: Option<u32>,
}

impl Tracker {
    fn ctrl_down(&self) -> bool {
        !self.ctrl_held.is_empty()
    }

    /// Feed one input. `ours` marks OpenDive's own synthetic input: it keeps
    /// the Ctrl state right but triggers nothing.
    pub fn feed(&mut self, keys: &Keys, input: Input, ours: bool) -> Option<Action> {
        match input {
            Input::KeyDown { code, time } => {
                if keys.ctrl.contains(&code) {
                    if !self.ctrl_held.contains(&code) {
                        self.ctrl_held.push(code);
                    }
                    return None;
                }
                if ours {
                    return None;
                }
                if keys.esc.contains(&code) {
                    // Holding Esc auto-repeats presses: only a fresh press counts.
                    if std::mem::replace(&mut self.esc_held, true) {
                        return None;
                    }
                    if let Some(prev) = self.last_esc
                        && time.wrapping_sub(prev) < ESC_TWICE_MS
                    {
                        self.last_esc = None;
                        return Some(Action::Event(HookEvent::Stop));
                    }
                    self.last_esc = Some(time);
                    return None;
                }
                if keys.space.contains(&code) && self.ctrl_down() {
                    if !std::mem::replace(&mut self.talking, true) {
                        return Some(Action::Event(HookEvent::TalkDown));
                    }
                    return None;
                }
                Some(Action::Interrupt)
            }
            Input::KeyUp { code } => {
                if keys.ctrl.contains(&code) {
                    self.ctrl_held.retain(|c| *c != code);
                    // Releasing Ctrl first also ends push to talk.
                    if !self.ctrl_down() && std::mem::replace(&mut self.talking, false) {
                        return Some(Action::Event(HookEvent::TalkUp));
                    }
                    return None;
                }
                if keys.esc.contains(&code) {
                    self.esc_held = false;
                }
                if keys.space.contains(&code) && std::mem::replace(&mut self.talking, false) {
                    return Some(Action::Event(HookEvent::TalkUp));
                }
                None
            }
            // Left, middle and right; the wheel (4 to 7) scrolls without taking over.
            Input::Button { button } if (1..=3).contains(&button) && !ours => {
                Some(Action::Interrupt)
            }
            Input::Button { .. } => None,
        }
    }
}

/// Parse the recorded protocol data into inputs. Anything that is not a key
/// or button event is skipped.
pub(crate) fn parse_record(data: &[u8]) -> Vec<Input> {
    let mut out = Vec::new();
    let mut rest = data;
    while rest.len() >= 32 {
        let kind = rest[0] & 0x7f;
        // Events and errors are 32 bytes; a reply carries its extra length.
        let len = if kind == 1 {
            32 + u32::from_ne_bytes([rest[4], rest[5], rest[6], rest[7]]) as usize * 4
        } else {
            32
        };
        let detail = rest[1];
        let time = u32::from_ne_bytes([rest[4], rest[5], rest[6], rest[7]]);
        match kind {
            xproto::KEY_PRESS_EVENT => out.push(Input::KeyDown { code: detail, time }),
            xproto::KEY_RELEASE_EVENT => out.push(Input::KeyUp { code: detail }),
            xproto::BUTTON_PRESS_EVENT => out.push(Input::Button { button: detail }),
            _ => {}
        }
        rest = &rest[len.min(rest.len())..];
    }
    out
}

// ---- X11 ----

const XK_ESCAPE: u32 = 0xff1b;
const XK_SPACE: u32 = 0x20;
const XK_CONTROL_L: u32 = 0xffe3;
const XK_CONTROL_R: u32 = 0xffe4;

fn read_keys(conn: &impl Connection) -> Result<Keys, String> {
    let setup = conn.setup();
    let (min, max) = (setup.min_keycode, setup.max_keycode);
    let map = conn
        .get_keyboard_mapping(min, max - min + 1)
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?;
    let per = map.keysyms_per_keycode.max(1) as usize;
    let mut keys = Keys::default();
    for (i, syms) in map.keysyms.chunks(per).enumerate() {
        let code = min.wrapping_add(i as u8);
        // The unshifted and shifted symbols of the first group.
        for &s in syms.iter().take(2) {
            let list = match s {
                XK_ESCAPE => &mut keys.esc,
                XK_SPACE => &mut keys.space,
                XK_CONTROL_L | XK_CONTROL_R => &mut keys.ctrl,
                _ => continue,
            };
            if !list.contains(&code) {
                list.push(code);
            }
        }
    }
    if keys.esc.is_empty() || keys.space.is_empty() || keys.ctrl.is_empty() {
        return Err("the keyboard map has no Esc, Space or Ctrl key".into());
    }
    Ok(keys)
}

/// Grab Ctrl+Space on the root window so the space is not typed while the
/// person talks. Every combination of Caps Lock and Num Lock is grabbed,
/// since X matches modifiers exactly. False if another program holds it.
fn grab_talk_key(conn: &impl Connection, root: xproto::Window, keys: &Keys) -> bool {
    let mut ok = true;
    for &code in &keys.space {
        for extra in [
            ModMask::from(0u16),
            ModMask::LOCK,
            ModMask::M2,
            ModMask::LOCK | ModMask::M2,
        ] {
            let r = conn
                .grab_key(
                    false,
                    root,
                    ModMask::CONTROL | extra,
                    code,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )
                .map_err(|e| e.to_string())
                .and_then(|c| c.check().map_err(|e| e.to_string()));
            ok &= r.is_ok();
        }
    }
    ok
}

/// Start listening on threads of their own. Errors when there is no X
/// display or the server lacks RECORD (then Esc twice can't stop a task).
pub fn start(signals: Signals, events: Sender<HookEvent>) -> Result<(), String> {
    if STATE.get().is_some() {
        return Err("the key listener is already running".into());
    }
    let (ctrl, screen) = x11rb::connect(None).map_err(|e| format!("no X display: {e}"))?;
    if ctrl
        .extension_information(record::X11_EXTENSION_NAME)
        .map_err(|e| e.to_string())?
        .is_none()
    {
        return Err("the X server has no RECORD extension".into());
    }
    ctrl.record_query_version(1, 13)
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?;
    let keys = read_keys(&ctrl)?;
    let root = ctrl.setup().roots[screen].root;
    if !grab_talk_key(&ctrl, root, &keys) {
        eprintln!(
            "opendive: another program holds Ctrl+Space; push to talk still works but the space may be typed"
        );
    }

    let rc = ctrl.generate_id().map_err(|e| e.to_string())?;
    let empty = record::Range8 { first: 0, last: 0 };
    let empty_ext = record::ExtRange {
        major: empty,
        minor: record::Range16 { first: 0, last: 0 },
    };
    let range = record::Range {
        core_requests: empty,
        core_replies: empty,
        ext_requests: empty_ext,
        ext_replies: empty_ext,
        delivered_events: empty,
        device_events: record::Range8 {
            first: xproto::KEY_PRESS_EVENT,
            last: xproto::BUTTON_RELEASE_EVENT,
        },
        errors: empty,
        client_started: false,
        client_died: false,
    };
    ctrl.record_create_context(rc, 0, &[record::CS::ALL_CLIENTS.into()], &[range])
        .map_err(|e| e.to_string())?
        .check()
        .map_err(|e| format!("RECORD refused: {e}"))?;

    let (data, _) = x11rb::connect(None).map_err(|e| format!("no X display: {e}"))?;
    let _ = STATE.set(Mutex::new(State { signals, events }));

    // The grab lives as long as this connection: keep it open, and drain
    // the grabbed key events nobody else reads.
    let ctrl = std::sync::Arc::new(ctrl);
    let grab = ctrl.clone();
    std::thread::Builder::new()
        .name("hotkey-grab".into())
        .spawn(move || while grab.wait_for_event().is_ok() {})
        .map_err(|e| e.to_string())?;
    // The server holds recorded events until it next flushes output to some
    // client. On a desktop that is at once (the focused app gets the key),
    // but a key nobody listens to could wait: a small round trip now and
    // then makes it flush. Often while a task runs, rarely otherwise.
    std::thread::Builder::new()
        .name("hotkey-flush".into())
        .spawn(move || {
            for tick in 0u64.. {
                std::thread::sleep(Duration::from_millis(40));
                if !AGENT_ACTIVE.load(Ordering::SeqCst) && tick % 10 != 0 {
                    continue;
                }
                let alive = ctrl
                    .get_input_focus()
                    .map(|c| c.reply().is_ok())
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
        })
        .map_err(|e| e.to_string())?;

    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    std::thread::Builder::new()
        .name("hotkey".into())
        .spawn(move || {
            const START_OF_DATA: u8 = 4;
            const FROM_SERVER: u8 = 0;
            let replies = match data.record_enable_context(rc) {
                Ok(r) => r,
                Err(e) => {
                    let _ = ready_tx.send(Err(e.to_string()));
                    return;
                }
            };
            let mut tracker = Tracker::default();
            for reply in replies {
                let Ok(reply) = reply else { break };
                if reply.category == START_OF_DATA {
                    HOOK_ALIVE.store(true, Ordering::SeqCst);
                    let _ = ready_tx.send(Ok(()));
                    continue;
                }
                if reply.category != FROM_SERVER || reply.client_swapped {
                    continue;
                }
                for input in parse_record(&reply.data) {
                    match tracker.feed(&keys, input, is_ours()) {
                        Some(Action::Event(ev)) => emit(ev),
                        Some(Action::Interrupt) => interrupt(),
                        None => {}
                    }
                }
            }
            HOOK_ALIVE.store(false, Ordering::SeqCst);
        })
        .map_err(|e| e.to_string())?;
    match ready_rx.recv_timeout(Duration::from_secs(3)) {
        Ok(r) => r,
        Err(_) => Err("the key listener did not start".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys() -> Keys {
        Keys {
            esc: vec![9],
            space: vec![65],
            ctrl: vec![37, 105],
        }
    }

    fn down(code: u8, time: u32) -> Input {
        Input::KeyDown { code, time }
    }

    fn up(code: u8) -> Input {
        Input::KeyUp { code }
    }

    #[test]
    fn esc_twice_within_600ms_stops() {
        let k = keys();
        let mut t = Tracker::default();
        assert_eq!(t.feed(&k, down(9, 1000), false), None);
        assert_eq!(t.feed(&k, up(9), false), None);
        assert_eq!(
            t.feed(&k, down(9, 1500), false),
            Some(Action::Event(HookEvent::Stop))
        );
        t.feed(&k, up(9), false);
        // The pair is used up: a third press starts over.
        assert_eq!(t.feed(&k, down(9, 1700), false), None);
    }

    #[test]
    fn esc_twice_too_slow_or_held_does_not_stop() {
        let k = keys();
        let mut t = Tracker::default();
        t.feed(&k, down(9, 1000), false);
        t.feed(&k, up(9), false);
        assert_eq!(t.feed(&k, down(9, 1600), false), None);
        t.feed(&k, up(9), false);
        // Auto-repeat while held is not a second press.
        let mut t = Tracker::default();
        t.feed(&k, down(9, 1000), false);
        assert_eq!(t.feed(&k, down(9, 1030), false), None);
        assert_eq!(t.feed(&k, down(9, 1060), false), None);
    }

    #[test]
    fn esc_twice_across_the_clock_wrap() {
        let k = keys();
        let mut t = Tracker::default();
        t.feed(&k, down(9, u32::MAX - 100), false);
        t.feed(&k, up(9), false);
        assert_eq!(
            t.feed(&k, down(9, 200), false),
            Some(Action::Event(HookEvent::Stop))
        );
    }

    #[test]
    fn our_own_esc_is_ignored() {
        let k = keys();
        let mut t = Tracker::default();
        t.feed(&k, down(9, 1000), true);
        t.feed(&k, up(9), true);
        assert_eq!(t.feed(&k, down(9, 1100), false), None);
    }

    #[test]
    fn ctrl_space_is_push_to_talk() {
        let k = keys();
        let mut t = Tracker::default();
        assert_eq!(t.feed(&k, down(37, 0), false), None);
        assert_eq!(
            t.feed(&k, down(65, 10), false),
            Some(Action::Event(HookEvent::TalkDown))
        );
        // Auto-repeat of the space starts nothing new.
        assert_eq!(t.feed(&k, down(65, 40), false), None);
        assert_eq!(
            t.feed(&k, up(65), false),
            Some(Action::Event(HookEvent::TalkUp))
        );
        assert_eq!(t.feed(&k, up(37), false), None);
    }

    #[test]
    fn releasing_ctrl_first_ends_talking() {
        let k = keys();
        let mut t = Tracker::default();
        t.feed(&k, down(105, 0), false);
        t.feed(&k, down(65, 10), false);
        assert_eq!(
            t.feed(&k, up(105), false),
            Some(Action::Event(HookEvent::TalkUp))
        );
        assert_eq!(t.feed(&k, up(65), false), None);
    }

    #[test]
    fn space_alone_and_other_keys_take_over() {
        let k = keys();
        let mut t = Tracker::default();
        assert_eq!(t.feed(&k, down(65, 0), false), Some(Action::Interrupt));
        assert_eq!(t.feed(&k, down(38, 0), false), Some(Action::Interrupt));
        assert_eq!(t.feed(&k, down(38, 0), true), None);
        // Ctrl alone does not.
        assert_eq!(t.feed(&k, down(37, 0), false), None);
        assert_eq!(
            t.feed(&k, Input::Button { button: 1 }, false),
            Some(Action::Interrupt)
        );
        assert_eq!(t.feed(&k, Input::Button { button: 4 }, false), None);
        assert_eq!(t.feed(&k, Input::Button { button: 3 }, true), None);
    }

    #[test]
    fn injected_ctrl_still_tracks_state() {
        let k = keys();
        let mut t = Tracker::default();
        t.feed(&k, down(37, 0), true);
        t.feed(&k, up(37), true);
        // Ctrl is up again, so a plain space is a takeover, not talk.
        assert_eq!(t.feed(&k, down(65, 5), false), Some(Action::Interrupt));
    }

    /// Needs an X server: `xvfb-run -a cargo test -- --ignored live_x_`.
    #[test]
    #[ignore]
    fn live_x_listener_sees_talk_and_esc_twice() {
        use x11rb::protocol::xtest::ConnectionExt as _;
        let (tx, rx) = std::sync::mpsc::channel();
        let signals = Signals::default();
        start(signals.clone(), tx).expect("listener starts");
        assert!(HOOK_ALIVE.load(Ordering::SeqCst));
        let (c, n) = x11rb::connect(None).unwrap();
        let keys = read_keys(&c).unwrap();
        let root = c.setup().roots[n].root;
        let send = |kind: u8, code: u8| {
            c.xtest_fake_input(kind, code, x11rb::CURRENT_TIME, root, 0, 0, 0)
                .unwrap();
            c.flush().unwrap();
            std::thread::sleep(Duration::from_millis(30));
        };
        let (ctrl, space, esc) = (keys.ctrl[0], keys.space[0], keys.esc[0]);
        send(xproto::KEY_PRESS_EVENT, ctrl);
        send(xproto::KEY_PRESS_EVENT, space);
        send(xproto::KEY_RELEASE_EVENT, space);
        send(xproto::KEY_RELEASE_EVENT, ctrl);
        send(xproto::KEY_PRESS_EVENT, esc);
        send(xproto::KEY_RELEASE_EVENT, esc);
        send(xproto::KEY_PRESS_EVENT, esc);
        send(xproto::KEY_RELEASE_EVENT, esc);
        let got: Vec<HookEvent> = (0..3)
            .filter_map(|_| rx.recv_timeout(Duration::from_secs(2)).ok())
            .collect();
        assert_eq!(
            got,
            vec![HookEvent::TalkDown, HookEvent::TalkUp, HookEvent::Stop]
        );
        assert!(signals.stopped());
        // A key while a task runs is a takeover.
        AGENT_ACTIVE.store(true, Ordering::SeqCst);
        signals.reset();
        let a = keys.space[0].wrapping_sub(27); // some other key (A on a PC map)
        send(xproto::KEY_PRESS_EVENT, a);
        send(xproto::KEY_RELEASE_EVENT, a);
        std::thread::sleep(Duration::from_millis(100));
        assert!(signals.taken_over());
        assert!(should_halt());
        AGENT_ACTIVE.store(false, Ordering::SeqCst);
    }

    #[test]
    fn parses_recorded_events() {
        let mut data = vec![0u8; 96];
        data[0] = xproto::KEY_PRESS_EVENT;
        data[1] = 9;
        data[4..8].copy_from_slice(&1234u32.to_ne_bytes());
        data[32] = xproto::KEY_RELEASE_EVENT;
        data[33] = 9;
        data[64] = xproto::BUTTON_PRESS_EVENT | 0x80; // sent-event bit
        data[65] = 1;
        assert_eq!(
            parse_record(&data),
            vec![down(9, 1234), up(9), Input::Button { button: 1 }]
        );
        assert!(parse_record(&data[..10]).is_empty());
    }
}
