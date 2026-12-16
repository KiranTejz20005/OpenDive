//! UI Automation: the front window's buttons, fields and links as `#N`
//! elements, and pressing or focusing them without the pointer.
//!
//! COM objects stay on one worker thread; the agent talks to it by message.
//! Password fields are listed as fields but their value is never read.

use std::mem::ManuallyDrop;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, VARIANT_FALSE};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_BSTR, VT_EMPTY, VariantClear};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, CUIAutomation8, ExpandCollapseState_Collapsed, IUIAutomation, IUIAutomation2,
    IUIAutomationCacheRequest, IUIAutomationCondition, IUIAutomationElement,
    IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern,
    IUIAutomationLegacyIAccessiblePattern, IUIAutomationSelectionItemPattern,
    IUIAutomationTogglePattern, TreeScope_Descendants, TreeScope_Element,
    UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId, UIA_ControlTypePropertyId,
    UIA_ExpandCollapsePatternId, UIA_HelpTextPropertyId, UIA_InvokePatternId,
    UIA_IsEnabledPropertyId, UIA_IsOffscreenPropertyId, UIA_IsPasswordPropertyId,
    UIA_LegacyIAccessiblePatternId, UIA_NamePropertyId, UIA_SelectionItemPatternId,
    UIA_TogglePatternId, UIA_ValueValuePropertyId,
};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
use windows::core::{BSTR, Interface};

use crate::elements::Element;

pub const MAX_ELEMENTS: usize = 600;

/// How long the agent waits for a read before going on without elements.
const READ_WAIT: Duration = Duration::from_millis(1500);
/// UI Automation gives up on one cross-process call after this long, so a huge
/// web page can't keep the worker busy (and the next press waiting) for the
/// default 20 s after the agent stopped waiting.
const CALL_TIMEOUT_MS: u32 = 1200;
/// Field values cost a cross-process call each; past this much of a read the
/// rest are skipped (their names and positions still come from the cache).
const VALUE_BUDGET: Duration = Duration::from_millis(250);

pub fn role(control_type: i32) -> &'static str {
    match control_type {
        50000 | 50031 => "button",
        50004 | 50030 => "field",
        50005 => "link",
        50019 => "tab",
        50011 => "menuitem",
        50029 => "cell",
        50007 | 50024 => "row",
        50002 => "checkbox",
        50013 => "radio",
        50003 => "combobox",
        50015 | 50016 => "slider",
        50020 => "text",
        _ => "group",
    }
}

fn listed(role: &str) -> bool {
    !matches!(role, "group" | "text")
}

#[derive(Clone, Copy)]
enum Way {
    Focus,
    Invoke,
    Toggle,
    Select,
    Expand,
    Default,
}

fn press_ways(role: &str) -> &'static [Way] {
    use Way::*;
    match role {
        "field" => &[Focus],
        "checkbox" => &[Toggle, Invoke, Default],
        "tab" | "radio" | "row" | "cell" => &[Select, Invoke, Default],
        "combobox" => &[Expand, Invoke, Default],
        _ => &[Invoke, Toggle, Select, Expand, Default],
    }
}

pub enum Op {
    Press,
    Focus,
}

enum Req {
    /// Read the foreground window: (screen region, frame size). With `adopt`
    /// false the elements are staged and only become the ones `Act` uses
    /// after `Adopt` (a read started early that the agent may not use).
    Read {
        region: [i32; 4],
        frame: (u32, u32),
        adopt: bool,
        reply: Sender<Vec<Element>>,
    },
    Adopt,
    Act(usize, Op, Sender<Result<(), String>>),
    /// Drop the element references held for `Act` (between tasks).
    Forget,
    /// Load UI Automation's proxies now, so the first real read is not the slow one.
    Warm,
}

pub struct Uia {
    tx: Sender<Req>,
}

/// A read started before the agent asked for it (see `Uia::prefetch`).
pub struct Pending {
    pub key: ([i32; 4], (u32, u32)),
    rx: Receiver<Vec<Element>>,
    sent: Instant,
}

fn s(b: windows::core::Result<BSTR>) -> String {
    b.map(|b| String::from_utf16_lossy(&b)).unwrap_or_default()
}

struct Worker {
    automation: IUIAutomation,
    cache: IUIAutomationCacheRequest,
    /// Control view and not offscreen, filtered inside UI Automation so
    /// offscreen elements are never marshalled to us.
    cond: Option<IUIAutomationCondition>,
    last: Vec<IUIAutomationElement>,
    staged: Option<Vec<IUIAutomationElement>>,
}

/// A VARIANT's string, freeing it either way.
fn variant_string(mut v: VARIANT) -> Option<String> {
    unsafe {
        let inner = &mut v.Anonymous.Anonymous;
        let out = if inner.vt == VT_BSTR {
            let b = ManuallyDrop::take(&mut inner.Anonymous.bstrVal);
            inner.vt = VT_EMPTY;
            Some(String::from_utf16_lossy(&b))
        } else {
            None
        };
        let _ = VariantClear(&mut v);
        out
    }
}

fn bool_variant(b: bool) -> VARIANT {
    let mut v = VARIANT::default();
    unsafe {
        let inner = &mut v.Anonymous.Anonymous;
        inner.vt = VT_BOOL;
        inner.Anonymous.boolVal = if b {
            windows::Win32::Foundation::VARIANT_TRUE
        } else {
            VARIANT_FALSE
        };
    }
    v
}

impl Worker {
    fn new() -> Result<Self, String> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            // CUIAutomation8 (Windows 8+) has call timeouts; the old class is the fallback.
            let automation: IUIAutomation =
                match CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) {
                    Ok(a) => a,
                    Err(_) => CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                        .map_err(|e| format!("UI Automation: {e}"))?,
                };
            if let Ok(a2) = automation.cast::<IUIAutomation2>() {
                let _ = a2.SetTransactionTimeout(CALL_TIMEOUT_MS);
                let _ = a2.SetConnectionTimeout(CALL_TIMEOUT_MS);
            }
            let cache = automation.CreateCacheRequest().map_err(|e| e.to_string())?;
            for p in [
                UIA_ControlTypePropertyId,
                UIA_NamePropertyId,
                UIA_AutomationIdPropertyId,
                UIA_HelpTextPropertyId,
                UIA_IsEnabledPropertyId,
                UIA_IsPasswordPropertyId,
                UIA_IsOffscreenPropertyId,
                UIA_BoundingRectanglePropertyId,
            ] {
                cache.AddProperty(p).map_err(|e| e.to_string())?;
            }
            cache
                .SetTreeScope(TreeScope_Element)
                .map_err(|e| e.to_string())?;
            let cond = automation.ControlViewCondition().ok().map(|view| {
                automation
                    .CreatePropertyCondition(UIA_IsOffscreenPropertyId, &bool_variant(false))
                    .and_then(|on| automation.CreateAndCondition(&view, &on))
                    .unwrap_or(view)
            });
            Ok(Worker {
                automation,
                cache,
                cond,
                last: Vec::new(),
                staged: None,
            })
        }
    }

    /// Touch UI Automation once (proxies, the connection to the front app).
    fn warm(&self) {
        unsafe {
            let hwnd = GetForegroundWindow();
            if !hwnd.is_invalid()
                && let Ok(el) = self.automation.ElementFromHandle(hwnd)
            {
                let _ = el.CurrentName();
            }
        }
    }

    /// Read the front window. `adopt` makes the result the one `act` uses at
    /// once; otherwise it waits in `staged` for `Adopt`.
    fn read(&mut self, region: [i32; 4], frame: (u32, u32), adopt: bool) -> Vec<Element> {
        self.staged = None;
        let mut found: Vec<IUIAutomationElement> = Vec::new();
        let out = self.read_into(region, frame, &mut found);
        if adopt {
            self.last = found;
        } else {
            self.staged = Some(found);
        }
        out
    }

    fn read_into(
        &self,
        region: [i32; 4],
        frame: (u32, u32),
        found: &mut Vec<IUIAutomationElement>,
    ) -> Vec<Element> {
        let t0 = Instant::now();
        let mut out = Vec::new();
        unsafe {
            let hwnd: HWND = GetForegroundWindow();
            if hwnd.is_invalid() {
                return out;
            }
            let Ok(root) = self.automation.ElementFromHandle(hwnd) else {
                return out;
            };
            let Some(cond) = self.cond.as_ref() else {
                return out;
            };
            let Ok(all) = root.FindAllBuildCache(TreeScope_Descendants, cond, &self.cache) else {
                return out;
            };
            let n = all.Length().unwrap_or(0).min(4000);
            let (sx, sy) = (
                frame.0 as f64 / region[2].max(1) as f64,
                frame.1 as f64 / region[3].max(1) as f64,
            );
            for i in 0..n {
                if out.len() >= MAX_ELEMENTS {
                    break;
                }
                let Ok(el) = all.GetElement(i) else { continue };
                let ct = el.CachedControlType().map(|c| c.0).unwrap_or(0);
                let role = role(ct);
                if !listed(role) || el.CachedIsOffscreen().map(|b| b.as_bool()).unwrap_or(false) {
                    continue;
                }
                let r = el.CachedBoundingRectangle().unwrap_or_default();
                let (w, h) = (r.right - r.left, r.bottom - r.top);
                if w <= 1 || h <= 1 {
                    continue;
                }
                let password = el.CachedIsPassword().map(|b| b.as_bool()).unwrap_or(false);
                let value = if !password
                    && matches!(role, "field" | "combobox" | "slider")
                    && t0.elapsed() < VALUE_BUDGET
                {
                    // One call for the value property, not two (pattern, then value).
                    el.GetCurrentPropertyValue(UIA_ValueValuePropertyId)
                        .ok()
                        .and_then(variant_string)
                        .map(|v| v.chars().take(200).collect::<String>())
                        .filter(|v| !v.is_empty())
                } else if password {
                    Some("(password)".into())
                } else {
                    None
                };
                let name = s(el.CachedName());
                let help = s(el.CachedHelpText());
                let id = s(el.CachedAutomationId());
                out.push(Element {
                    role: role.into(),
                    title: (!name.trim().is_empty()).then_some(name),
                    label: (!help.trim().is_empty()).then_some(help),
                    placeholder: None,
                    id: (!id.trim().is_empty()).then_some(id),
                    value,
                    enabled: el.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(true),
                    x: ((r.left - region[0]) as f64 * sx).round() as i32,
                    y: ((r.top - region[1]) as f64 * sy).round() as i32,
                    w: (w as f64 * sx).round() as i32,
                    h: (h as f64 * sy).round() as i32,
                    handle: found.len(),
                });
                found.push(el);
            }
        }
        out
    }

    fn act(&self, handle: usize, op: Op) -> Result<(), String> {
        let el = self.last.get(handle).ok_or("stale_target")?;
        unsafe {
            // Stale check: the element must still be on screen where it was.
            if el
                .CurrentBoundingRectangle()
                .map(|r| r.right - r.left <= 0)
                .unwrap_or(true)
            {
                return Err("stale_target: the element is gone".into());
            }
            match op {
                Op::Focus => el.SetFocus().map_err(|e| format!("focus failed: {e}")),
                Op::Press => {
                    let role = role(el.CurrentControlType().map(|c| c.0).unwrap_or(0));
                    for way in press_ways(role) {
                        let ok = match way {
                            Way::Focus => el.SetFocus().is_ok(),
                            Way::Invoke => el
                                .GetCurrentPatternAs::<IUIAutomationInvokePattern>(
                                    UIA_InvokePatternId,
                                )
                                .and_then(|p| p.Invoke())
                                .is_ok(),
                            Way::Toggle => el
                                .GetCurrentPatternAs::<IUIAutomationTogglePattern>(
                                    UIA_TogglePatternId,
                                )
                                .and_then(|p| p.Toggle())
                                .is_ok(),
                            Way::Select => el
                                .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                                    UIA_SelectionItemPatternId,
                                )
                                .and_then(|p| p.Select())
                                .is_ok(),
                            Way::Expand => el
                                .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                                    UIA_ExpandCollapsePatternId,
                                )
                                .and_then(|p| {
                                    if p.CurrentExpandCollapseState()?
                                        == ExpandCollapseState_Collapsed
                                    {
                                        p.Expand()
                                    } else {
                                        p.Collapse()
                                    }
                                })
                                .is_ok(),
                            Way::Default => el
                                .GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
                                    UIA_LegacyIAccessiblePatternId,
                                )
                                .and_then(|p| p.DoDefaultAction())
                                .is_ok(),
                        };
                        if ok {
                            return Ok(());
                        }
                    }
                    Err("no_pattern".into())
                }
            }
        }
    }
}

fn worker(rx: Receiver<Req>) {
    let mut w = Worker::new().ok();
    for req in rx {
        match req {
            Req::Read {
                region,
                frame,
                adopt,
                reply,
            } => {
                let _ = reply.send(
                    w.as_mut()
                        .map(|w| w.read(region, frame, adopt))
                        .unwrap_or_default(),
                );
            }
            Req::Adopt => {
                if let Some(w) = w.as_mut()
                    && let Some(s) = w.staged.take()
                {
                    w.last = s;
                }
            }
            Req::Forget => {
                if let Some(w) = w.as_mut() {
                    w.last = Vec::new();
                    w.staged = None;
                }
            }
            Req::Warm => {
                if let Some(w) = w.as_ref() {
                    w.warm();
                }
            }
            Req::Act(h, op, reply) => {
                let _ = reply.send(
                    w.as_ref()
                        .ok_or_else(|| "UI Automation is unavailable".to_string())
                        .and_then(|w| w.act(h, op)),
                );
            }
        }
    }
}

impl Uia {
    pub fn start() -> Self {
        let (tx, rx) = channel();
        std::thread::Builder::new()
            .name("uia".into())
            .spawn(move || worker(rx))
            .expect("uia thread");
        Uia { tx }
    }

    /// The foreground window's elements, in frame pixels. Gives up after 1.5 s
    /// (a huge web page), returning none.
    pub fn read(&self, region: [i32; 4], frame: (u32, u32)) -> Vec<Element> {
        let (tx, rx) = channel();
        let req = Req::Read {
            region,
            frame,
            adopt: true,
            reply: tx,
        };
        if self.tx.send(req).is_err() {
            return Vec::new();
        }
        rx.recv_timeout(READ_WAIT).unwrap_or_default()
    }

    /// Start reading now (while the screenshot is scaled and encoded); `finish`
    /// collects it. Until then the elements a press uses stay the old ones.
    pub fn prefetch(&self, region: [i32; 4], frame: (u32, u32)) -> Option<Pending> {
        let (tx, rx) = channel();
        let req = Req::Read {
            region,
            frame,
            adopt: false,
            reply: tx,
        };
        self.tx.send(req).ok()?;
        Some(Pending {
            key: (region, frame),
            rx,
            sent: Instant::now(),
        })
    }

    /// The elements of a `prefetch`, now the ones presses act on. Waits at most
    /// what is left of the 1.5 s a read gets.
    pub fn finish(&self, p: Pending) -> Vec<Element> {
        let left = READ_WAIT.saturating_sub(p.sent.elapsed());
        let list = p.rx.recv_timeout(left).unwrap_or_default();
        // Queued after the read, so it lands even when the read is late.
        let _ = self.tx.send(Req::Adopt);
        list
    }

    /// Drop element references between tasks (the worker thread stays).
    pub fn forget(&self) {
        let _ = self.tx.send(Req::Forget);
    }

    /// Load UI Automation ahead of the first read.
    pub fn warm(&self) {
        let _ = self.tx.send(Req::Warm);
    }

    pub fn act(&self, handle: usize, op: Op) -> Result<(), String> {
        let (tx, rx) = channel();
        self.tx
            .send(Req::Act(handle, op, tx))
            .map_err(|_| "UI Automation stopped".to_string())?;
        rx.recv_timeout(Duration::from_secs(3))
            .map_err(|_| "UI Automation did not answer".to_string())?
    }
}
