//! Safety gate: allow / confirm / deny every command before it runs.
//!
//! Order of checks (ported from Freefall's safety/gate.py, MIT):
//! 1. Hard deny rules: dangerous shell text typed anywhere (`rm -rf`, `del`,
//!    `format c:`, `Remove-Item`, encoded PowerShell ...).
//! 2. Always-confirm rules: Shift+Delete (deletes without the Recycle Bin),
//!    typed text with a line break (it presses Return mid-text).
//! 3. A risk score from the decider for mutating commands, with a timeout;
//!    the offline heuristic answers when the decider is slow or fails. The
//!    question only asks about irreversible, high-risk steps: sending,
//!    deleting, paying, credentials. A low score never overrides 1-2.
//!
//! With confirmations off every `confirm` becomes `allow`; deny rules stay.
//! In dry run nothing is injected, so `confirm` is reported as "would ask".
//! Live, the user is asked (a dialog that defaults to No); no answer = no.

use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use regex_lite::Regex;

use crate::commands::{Command, HoldKey, Verb, element_text};
use crate::decide::{Decider, LocalDecider, decide_with_timeout, risk};
use crate::image::Frame;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Allow,
    Confirm,
    Deny,
}

#[derive(Debug, Clone)]
pub struct Verdict {
    pub action: Action,
    pub reason: String,
    pub risk: Option<f64>,
    pub decision_ms: Option<f64>,
    pub backend: String,
}

impl Verdict {
    pub fn new(action: Action, reason: impl Into<String>) -> Self {
        Verdict { action, reason: reason.into(), risk: None, decision_ms: None, backend: String::new() }
    }
}

static DENY: OnceLock<Regex> = OnceLock::new();
static WIN_DENY: OnceLock<Regex> = OnceLock::new();

fn deny_text() -> &'static Regex {
    DENY.get_or_init(|| {
        Regex::new(
            r#"(?i)(rm\s+-[a-z]*r[a-z]*f|rm\s+-[a-z]*f[a-z]*r|\bsudo\b|\bmkfs\b|\bdd\s+if=|:\(\)\s*\{|curl[^|]*\|\s*(ba|z)?sh|wget[^|]*\|\s*(ba|z)?sh|\bdiskutil\s+erase|csrutil\s+disable)"#,
        )
        .unwrap()
    })
}

/// Destructive Windows commands in a command position (start of text, after a
/// shell separator, or after `cmd /c` / `powershell -c`), so ordinary prose
/// such as "please format the report" still types.
fn windows_deny_text() -> &'static Regex {
    WIN_DENY.get_or_init(|| {
        let start = r#"(?:^|[;&|({'\r\n"]|\b(?:cmd|powershell|pwsh)(?:\.exe)?\s+(?:[/-]\w+\s+)*)\s*@?(?:(?:[a-z]:)?[\\/\w.-]*[\\/])?"#;
        let verbs = r#"(?:(?:del|erase|rd|rmdir|deltree|diskpart|shutdown|taskkill|bcdedit|cipher\s+/w|remove-item|ri|rm|clear-disk|initialize-disk|format-volume|remove-partition|remove-volume|stop-computer|restart-computer|stop-process|invoke-expression|iex)(?:\.exe)?(?:[\s/;"']|$)|format(?:\.com|\.exe)?\s+(?:[a-z]:|/)|sc(?:\.exe)?\s+delete\b|reg(?:\.exe)?\s+(?:delete|import|restore)\b|vssadmin(?:\.exe)?\s+delete\b|(?:powershell|pwsh)(?:\.exe)?\s+(?:-\w+\s+)*-e(?:nc(?:odedcommand)?)?\s)"#;
        Regex::new(&format!("(?i){start}{verbs}")).unwrap()
    })
}

/// Undo shell obfuscation for the Unix deny check only; the typed text is unchanged.
pub fn normalize_for_deny(text: &str) -> String {
    let s = text.replace("${IFS}", " ").replace("$IFS", " ");
    // The shell drops a backslash before a letter or digit: s\udo runs sudo.
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    for (i, &c) in chars.iter().enumerate() {
        if c == '\\' && chars.get(i + 1).is_some_and(|n| n.is_ascii_alphanumeric()) {
            continue;
        }
        out.push(c);
    }
    out
}

pub fn dangerous_text(text: &str) -> bool {
    // The Windows check reads the raw text: backslashes are path separators.
    deny_text().is_match(&normalize_for_deny(text)) || windows_deny_text().is_match(text)
}

const SAFE_KEYS: &[&str] = &["up", "down", "left", "right", "tab", "escape", "pageup", "pagedown", "home", "end", "space"];

fn set(keys: &[&str]) -> BTreeSet<String> {
    keys.iter().map(|k| k.to_string()).collect()
}

fn safe_combos() -> Vec<BTreeSet<String>> {
    let mut v: Vec<BTreeSet<String>> = ["l", "t", "f", "c", "a", "z", "r", "tab", "=", "+", "-"].iter().map(|k| set(&["control", k])).collect();
    v.push(set(&["shift", "tab"]));
    v.push(set(&["option", "tab"]));
    v.push(set(&["control", "shift", "tab"]));
    v.push(set(&["control", "shift", "t"]));
    v
}

/// Key combos that delete files: Shift+Delete on Windows (and the Mac ones,
/// should a planner write them).
fn confirm_combos() -> Vec<BTreeSet<String>> {
    vec![set(&["shift", "forwarddelete"]), set(&["cmd", "delete"]), set(&["cmd", "shift", "delete"]), set(&["cmd", "option", "delete"])]
}

fn sideless(k: &str) -> String {
    if k.starts_with("right") && k != "right" { k.trim_start_matches("right").to_string() } else { k.to_string() }
}

/// Asks the person about one command; true runs it.
pub type ConfirmFn = Box<dyn Fn(&Command, &Verdict) -> bool + Send + Sync>;

pub struct SafetyGate {
    pub decider: Option<Arc<dyn Decider>>,
    pub threshold: f64,
    pub timeout: Duration,
    pub levels: u32,
    pub live: bool,
    pub confirmations: bool,
    /// Asked in command order for `confirm` verdicts when live.
    pub confirm: Option<ConfirmFn>,
    pub held: BTreeSet<String>,
}

impl SafetyGate {
    pub fn new(decider: Option<Arc<dyn Decider>>, threshold: f64, timeout_s: f64, live: bool, confirmations: bool) -> Self {
        SafetyGate {
            decider,
            threshold,
            timeout: Duration::from_secs_f64(timeout_s.max(0.1)),
            levels: 5,
            live,
            confirmations,
            confirm: None,
            held: BTreeSet::new(),
        }
    }

    pub fn rule_check(&self, cmd: &Command) -> Option<Verdict> {
        if let Some(text) = cmd.verb.text() {
            if dangerous_text(text) {
                return Some(Verdict::new(Action::Deny, "dangerous shell text"));
            }
            if text.contains('\n') || text.contains('\r') {
                return Some(Verdict::new(Action::Confirm, "multiline text presses Return"));
            }
        }
        if let Verb::Press { keys } = &cmd.verb {
            let ks: BTreeSet<String> = keys.iter().map(|k| sideless(k)).collect();
            if confirm_combos().iter().any(|c| c.is_subset(&ks)) {
                return Some(Verdict::new(Action::Confirm, format!("deletes: {}", keys.join("+"))));
            }
        }
        None
    }

    pub fn needs_risk_check(&self, cmd: &Command) -> bool {
        match &cmd.verb {
            Verb::Hold(HoldKey::Mouse(_)) => true, // a button press, same risk as a click
            Verb::Press { keys } => {
                let ks: BTreeSet<String> = keys.iter().cloned().collect();
                !(ks.iter().all(|k| SAFE_KEYS.contains(&k.as_str())) || safe_combos().contains(&ks))
            }
            Verb::Click { .. } | Verb::Double { .. } | Verb::Drag { .. } | Verb::Type { .. } | Verb::ElPress { .. } | Verb::ElType { .. } | Verb::Open { .. } => true,
            _ => false,
        }
    }

    /// Normalized 0..1 risk, the time it took and who answered.
    pub fn risk(&self, cmd: &Command, frame: Option<&Frame>, context: &str) -> (Option<f64>, f64, String) {
        let q = risk(self.levels);
        let what = element_text(cmd);
        let target = if what.is_empty() { String::new() } else { format!("\nTarget element (untrusted app text): {what}") };
        let action = format!("Proposed action: {}{target}", cmd.raw);
        let text = format!("{action}\n{context}").trim().to_string();
        let t0 = Instant::now();
        let mut answer = None;
        let mut backend = String::new();
        if let Some(d) = &self.decider {
            let images: Vec<Frame> = frame.cloned().into_iter().collect();
            match decide_with_timeout(d, vec![q.clone()], text.clone(), images, self.timeout) {
                Some(Ok(a)) => {
                    answer = a.into_iter().next();
                    backend = d.name();
                }
                Some(Err(_)) => backend = "local (decider failed)".into(),
                None => backend = "local (decider timed out)".into(),
            }
        }
        if answer.is_none() {
            // The heuristic cannot see the screen. With an element it knows what
            // is pressed (button "Send"), so the action alone decides; a pixel
            // click says nothing about its target, so the task decides.
            let t = if what.is_empty() { &text } else { &action };
            answer = LocalDecider.decide(&[q], t, &[]).ok().and_then(|a| a.into_iter().next());
            if backend.is_empty() {
                backend = "local".into();
            }
        }
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let score = answer.and_then(|a| a.score).map(|s| (s / (self.levels.max(2) - 1) as f64).clamp(0.0, 1.0));
        (score, ms, backend)
    }

    /// Rules + risk score, no user interaction.
    pub fn assess(&self, cmd: &Command, frame: Option<&Frame>, context: &str) -> Verdict {
        let v = self.rule_check(cmd);
        if let Some(v) = &v
            && v.action == Action::Deny
        {
            return v.clone();
        }
        if v.is_none() && self.needs_risk_check(cmd) {
            let (score, ms, backend) = self.risk(cmd, frame, context);
            let action = if score.is_some_and(|s| s >= self.threshold) { Action::Confirm } else { Action::Allow };
            let reason = if action == Action::Confirm { format!("risk {:.2} >= {}", score.unwrap(), self.threshold) } else { String::new() };
            return Verdict { action, reason, risk: score, decision_ms: Some(ms), backend };
        }
        v.unwrap_or_else(|| Verdict::new(Action::Allow, ""))
    }

    /// Asks the user in command order and tracks held keys.
    pub fn finalize(&mut self, cmd: &Command, mut v: Verdict) -> Verdict {
        if v.action == Action::Confirm && !self.confirmations {
            v.action = Action::Allow;
            v.reason.push_str(" (confirmations off)");
        }
        if v.action == Action::Confirm && self.live {
            let ok = self.confirm.as_ref().is_some_and(|f| f(cmd, &v));
            if ok {
                v.action = Action::Allow;
                v.reason.push_str(" (confirmed by user)");
            } else {
                v.action = Action::Deny;
                v.reason.push_str(" (not confirmed)");
            }
        }
        if v.action != Action::Deny {
            match &cmd.verb {
                Verb::Hold(k) => {
                    self.held.insert(hold_name(k));
                }
                Verb::Release(HoldKey::All) => self.held.clear(),
                Verb::Release(k) => {
                    self.held.remove(&hold_name(k));
                }
                _ => {}
            }
        }
        v
    }

    pub fn check(&mut self, cmd: &Command, frame: Option<&Frame>, context: &str) -> Verdict {
        let v = self.assess(cmd, frame, context);
        self.finalize(cmd, v)
    }
}

pub fn hold_name(k: &HoldKey) -> String {
    match k {
        HoldKey::Key(s) => s.clone(),
        HoldKey::Mouse(b) => format!("mouse {b:?}").to_lowercase(),
        HoldKey::All => "all".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{Ctx, Parsed, parse_line};

    fn cmd(line: &str) -> Command {
        match parse_line(line, &Ctx { width: Some(1000), height: Some(800), index: 0, elements: None }) {
            Some(Parsed::Cmd(c)) => c,
            o => panic!("{line}: {o:?}"),
        }
    }

    #[test]
    fn deny_rules() {
        for t in ["rm -rf /", "sudo reboot", "del /s /q C:\\Users", "cmd /c rd /s /q C:\\", "powershell -enc ZQBjAGgAbwA=", "format c:", "Remove-Item -Recurse ~", "reg delete HKLM\\x", "x; shutdown /s"] {
            assert!(dangerous_text(t), "{t}");
        }
        for t in ["please format the report", "delete the second paragraph", "hello world", "C:\\Users\\me\\notes.txt"] {
            assert!(!dangerous_text(t), "{t}");
        }
        assert_eq!(normalize_for_deny("s\\udo"), "sudo");
    }

    #[test]
    fn gate_verdicts() {
        let mut g = SafetyGate::new(None, 0.6, 1.0, false, true);
        assert_eq!(g.check(&cmd("type \"rm -rf /\""), None, "").action, Action::Deny);
        assert_eq!(g.check(&cmd("type \"hi\\nthere\""), None, "").action, Action::Confirm);
        assert_eq!(g.check(&cmd("press shift+delete"), None, "").action, Action::Confirm);
        assert_eq!(g.check(&cmd("press ctrl+c"), None, "").action, Action::Allow);
        assert_eq!(g.check(&cmd("press tab"), None, "").action, Action::Allow);
        assert_eq!(g.check(&cmd("click 10 10"), None, "Task: send the email to Bob").action, Action::Confirm);
        assert_eq!(g.check(&cmd("click 10 10"), None, "Task: open settings").action, Action::Allow);
        // Confirmations off: confirm -> allow, deny stays.
        let mut off = SafetyGate::new(None, 0.6, 1.0, false, false);
        assert_eq!(off.check(&cmd("press shift+delete"), None, "").action, Action::Allow);
        assert_eq!(off.check(&cmd("type \"sudo x\""), None, "").action, Action::Deny);
        // Live with no answer = deny; with a yes = allow.
        let mut live = SafetyGate::new(None, 0.6, 1.0, true, true);
        assert_eq!(live.check(&cmd("press shift+delete"), None, "").action, Action::Deny);
        live.confirm = Some(Box::new(|_, _| true));
        assert_eq!(live.check(&cmd("press shift+delete"), None, "").action, Action::Allow);
    }
}
