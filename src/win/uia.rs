//! UI Automation: the front window's buttons, fields and links as `#N`
//! elements, and pressing or focusing them without the pointer.
//!
//! COM objects stay on one worker thread; the agent talks to it by message.
//! Password fields are listed as fields but their value is never read.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, ExpandCollapseState_Collapsed, IUIAutomation, IUIAutomationCacheRequest,
    IUIAutomationElement, IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern,
    IUIAutomationLegacyIAccessiblePattern, IUIAutomationSelectionItemPattern,
    IUIAutomationTogglePattern, IUIAutomationValuePattern, TreeScope_Descendants,
    TreeScope_Element, UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId,
    UIA_ControlTypePropertyId, UIA_ExpandCollapsePatternId, UIA_HelpTextPropertyId,
    UIA_InvokePatternId, UIA_IsEnabledPropertyId, UIA_IsOffscreenPropertyId,
    UIA_IsPasswordPropertyId, UIA_LegacyIAccessiblePatternId, UIA_NamePropertyId,
    UIA_SelectionItemPatternId, UIA_TogglePatternId, UIA_ValuePatternId,
};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
use windows::core::BSTR;

use crate::elements::Element;

pub const MAX_ELEMENTS: usize = 600;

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
    /// Read the foreground window: (screen region, frame size).
    Read([i32; 4], (u32, u32), Sender<Vec<Element>>),
    Act(usize, Op, Sender<Result<(), String>>),
}

pub struct Uia {
    tx: Sender<Req>,
}

fn s(b: windows::core::Result<BSTR>) -> String {
    b.map(|b| String::from_utf16_lossy(&b)).unwrap_or_default()
}

struct Worker {
    automation: IUIAutomation,
    cache: IUIAutomationCacheRequest,
    last: Vec<IUIAutomationElement>,
}

impl Worker {
    fn new() -> Result<Self, String> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let automation: IUIAutomation =
                CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| format!("UI Automation: {e}"))?;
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
            Ok(Worker {
                automation,
                cache,
                last: Vec::new(),
            })
        }
    }

    fn read(&mut self, region: [i32; 4], frame: (u32, u32)) -> Vec<Element> {
        self.last.clear();
        let mut out = Vec::new();
        unsafe {
            let hwnd: HWND = GetForegroundWindow();
            if hwnd.is_invalid() {
                return out;
            }
            let Ok(root) = self.automation.ElementFromHandle(hwnd) else {
                return out;
            };
            let Ok(cond) = self.automation.ControlViewCondition() else {
                return out;
            };
            let Ok(all) = root.FindAllBuildCache(TreeScope_Descendants, &cond, &self.cache) else {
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
                let value = if !password && matches!(role, "field" | "combobox" | "slider") {
                    el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                        .and_then(|p| p.CurrentValue())
                        .ok()
                        .map(|v| {
                            String::from_utf16_lossy(&v)
                                .chars()
                                .take(200)
                                .collect::<String>()
                        })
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
                    handle: self.last.len(),
                });
                self.last.push(el);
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
            Req::Read(region, frame, reply) => {
                let _ = reply.send(
                    w.as_mut()
                        .map(|w| w.read(region, frame))
                        .unwrap_or_default(),
                );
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
        if self.tx.send(Req::Read(region, frame, tx)).is_err() {
            return Vec::new();
        }
        rx.recv_timeout(Duration::from_millis(1500))
            .unwrap_or_default()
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
