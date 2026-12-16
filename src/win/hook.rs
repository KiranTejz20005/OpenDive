//! Low-level keyboard and mouse hooks:
//! - Esc pressed twice within 600 ms stops the running task (the kill switch).
//! - The person's own key presses and clicks while a task runs interrupt it,
//!   so OpenDive never fights them for the keyboard.
//! - Holding Ctrl+Space is push to talk (the Space is swallowed).
//!
//! OpenDive's own injected input carries `input::TAG` and is ignored.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT,
    SetWindowsHookExW, TranslateMessage, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP,
    WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_RBUTTONDOWN, WM_SYSKEYDOWN, WM_SYSKEYUP,
};
use windows::core::PCWSTR;

use super::input::TAG;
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
/// True while both hooks are installed and their message loop runs. Without
/// them Esc twice can't stop the agent, so the computer refuses to act.
pub static HOOK_ALIVE: AtomicBool = AtomicBool::new(false);
static TALKING: AtomicBool = AtomicBool::new(false);
static LAST_ESC: AtomicU32 = AtomicU32::new(0);

const VK_ESCAPE: u32 = 0x1B;
const VK_SPACE: u32 = 0x20;
const LLKHF_INJECTED: u32 = 0x10;
const LLMHF_INJECTED: u32 = 0x01;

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

fn interrupt() {
    if AGENT_ACTIVE.load(Ordering::SeqCst)
        && let Some(s) = STATE.get()
        && let Ok(s) = s.lock()
    {
        s.signals.interrupted.store(true, Ordering::SeqCst);
    }
}

fn ctrl_down() -> bool {
    unsafe { GetAsyncKeyState(0x11) as u16 & 0x8000 != 0 }
}

unsafe extern "system" fn keyboard(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let k = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let ours = k.dwExtraInfo == TAG || k.flags.0 & LLKHF_INJECTED != 0 && k.dwExtraInfo == TAG;
        let msg = wparam.0 as u32;
        let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
        if !ours {
            if k.vkCode == VK_ESCAPE && down {
                let prev = LAST_ESC.swap(k.time, Ordering::SeqCst);
                if prev != 0 && k.time.wrapping_sub(prev) < 600 {
                    LAST_ESC.store(0, Ordering::SeqCst);
                    emit(HookEvent::Stop);
                }
            } else if k.vkCode == VK_SPACE && down && ctrl_down() {
                if !TALKING.swap(true, Ordering::SeqCst) {
                    emit(HookEvent::TalkDown);
                }
                return LRESULT(1); // swallow: no space typed while talking
            } else if k.vkCode == VK_SPACE && up && TALKING.swap(false, Ordering::SeqCst) {
                emit(HookEvent::TalkUp);
                return LRESULT(1);
            } else if down && k.vkCode != 0x11 && k.vkCode != 0xA2 && k.vkCode != 0xA3 {
                interrupt();
            }
            // Releasing Ctrl first also ends push to talk.
            if up
                && (k.vkCode == 0x11 || k.vkCode == 0xA2 || k.vkCode == 0xA3)
                && TALKING.swap(false, Ordering::SeqCst)
            {
                emit(HookEvent::TalkUp);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn mouse(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let m = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        let injected = m.flags & LLMHF_INJECTED != 0;
        let msg = wparam.0 as u32;
        if !(injected && m.dwExtraInfo == TAG)
            && !injected
            && matches!(msg, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN)
        {
            interrupt();
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Install both hooks on their own thread (they need a message loop).
/// Waits until they are in; returns false if Windows refused them.
pub fn start(signals: Signals, events: Sender<HookEvent>) -> bool {
    let _ = STATE.set(Mutex::new(State { signals, events }));
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("hooks".into())
        .spawn(move || unsafe {
            let module = GetModuleHandleW(PCWSTR::null()).ok();
            let k = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard), module.map(|m| m.into()), 0);
            let m = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse), module.map(|m| m.into()), 0);
            let ok = k.is_ok() && m.is_ok();
            HOOK_ALIVE.store(ok, Ordering::SeqCst);
            let _ = ready_tx.send(ok);
            let mut msg = MSG::default();
            loop {
                let r = GetMessageW(&mut msg, None, 0, 0);
                if r.0 <= 0 {
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            HOOK_ALIVE.store(false, Ordering::SeqCst);
        })
        .expect("hook thread");
    ready_rx
        .recv_timeout(std::time::Duration::from_secs(3))
        .unwrap_or(false)
}
