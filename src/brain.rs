//! The agent loop: screenshot -> planner stream -> each command line runs the
//! moment it is complete -> settle -> next turn, until `done`, a question for
//! the user, a stop, or the turn / time budget runs out.
//!
//! Synchronous and single-threaded on purpose: the stream reader calls back
//! per text chunk, so a command runs while the model is still writing the next
//! one, without an async runtime.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::commands::{
    Command, HoldKey, LineParser, Parsed, Space, TaskOp, Verb, describe, holds_modifier,
};
use crate::computer::Computer;
use crate::config::{Config, Mode, redact};
use crate::decide::{Decider, decide_with_timeout, step_done};
use crate::elements::ElementTable;
use crate::image::Frame;
use crate::instant;
use crate::prompt::{Context, build_context, system_prompt};
use crate::providers::{Message, Provider, coordinate_space};
use crate::routines::Recording;
use crate::safety::{Action, SafetyGate};
use crate::tasks::TaskStore;

/// How the brain talks to the person: log lines, spoken replies, confirmations.
pub trait Ui: Send + Sync {
    fn print(&self, line: &str);
    fn say(&self, text: &str) {
        self.print(&format!("say: {text}"));
    }
    /// Ask before a risky step. No answer means no.
    fn confirm(&self, _what: &str, _reason: &str) -> bool {
        false
    }
}

/// Prints to stdout; answers confirmations from the terminal.
pub struct TerminalUi {
    pub ask: bool,
}

impl Ui for TerminalUi {
    fn print(&self, line: &str) {
        println!("{line}");
    }
    fn confirm(&self, what: &str, reason: &str) -> bool {
        if !self.ask {
            return false;
        }
        print!("\n[confirm] {what}  ({reason}). Run it? [y/N] ");
        let _ = std::io::stdout().flush();
        let mut s = String::new();
        std::io::stdin().read_line(&mut s).is_ok()
            && matches!(s.trim().to_lowercase().as_str(), "y" | "yes")
    }
}

/// Stop and interrupt flags shared with the keyboard hook (Esc twice) and the tray.
#[derive(Clone, Default)]
pub struct Signals {
    pub stop: Arc<AtomicBool>,
    pub interrupted: Arc<AtomicBool>,
}

impl Signals {
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
    pub fn reset(&self) {
        self.stop.store(false, Ordering::SeqCst);
        self.interrupted.store(false, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunResult {
    /// done | asked | unverified | max_turns | timeout | stopped | error
    pub status: String,
    pub summary: String,
    pub turns: u32,
    pub commands: u32,
    pub error: Option<String>,
}

impl RunResult {
    fn new(status: &str) -> Self {
        RunResult {
            status: status.into(),
            summary: String::new(),
            turns: 0,
            commands: 0,
            error: None,
        }
    }
}

/// Keys the system handles, not the app in front. Refused in Background mode.
pub fn global_shortcut(cmd: &Command) -> bool {
    let Verb::Press { keys } = &cmd.verb else {
        return false;
    };
    let ks: BTreeSet<&str> = keys.iter().map(|k| k.as_str()).collect();
    ks.contains("cmd")
        || ks.contains("rightcmd")
        || (ks.contains("option") && (ks.contains("tab") || ks.contains("escape")))
        || (ks.contains("control") && ks.contains("escape"))
        || (ks.contains("control") && ks.contains("option") && ks.contains("forwarddelete"))
}

/// Append-only JSONL run log, for `opendive replay`.
pub struct RunLog {
    file: Option<std::fs::File>,
    start: Instant,
    pub path: Option<PathBuf>,
}

impl RunLog {
    pub fn open(dir: Option<PathBuf>) -> Self {
        let (file, path) = match dir {
            Some(d) => {
                let _ = std::fs::create_dir_all(&d);
                let stamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                let p = d.join(format!("run-{stamp}.jsonl"));
                (std::fs::File::create(&p).ok(), Some(p))
            }
            None => (None, None),
        };
        RunLog {
            file,
            start: Instant::now(),
            path,
        }
    }
    pub fn log(&mut self, kind: &str, mut data: serde_json::Value) {
        if let Some(f) = &mut self.file {
            data["kind"] = json!(kind);
            data["t"] = json!((self.start.elapsed().as_secs_f64() * 1000.0).round() / 1000.0);
            let _ = writeln!(f, "{}", redact(&data.to_string()));
        }
    }
}

pub struct Agent<'a> {
    pub cfg: Config,
    pub provider: Arc<dyn Provider>,
    pub decider: Option<Arc<dyn Decider>>,
    pub computer: &'a mut dyn Computer,
    pub ui: Arc<dyn Ui>,
    pub signals: Signals,
    pub tasks: TaskStore,
    pub log: RunLog,
    /// What the user said, newest last (voice).
    pub transcript: Vec<String>,
    /// Earlier questions and answers in Guide mode.
    pub history: Vec<String>,
    last_scroll: Option<(f64, i64, i64)>,
    born: Instant,
    /// Steps accepted for this task. None outside `run`.
    recording: Option<Recording>,
    /// Last successful mutating command, cleared by settle.
    last_mutation: Option<LastMutation>,
}

/// A command settle may have to report as unchanged.
struct LastMutation {
    line: String,
    kind: MutationKind,
}

enum MutationKind {
    /// `press` whose keys include return.
    Return,
    /// click, double, or an element press.
    Click,
    Other,
}

/// Per-turn state.
#[derive(Default)]
struct Turn {
    verbs: BTreeSet<&'static str>,
    commands: u32,
    mutated: bool,
    done: Option<String>,
    said: Vec<String>,
    inspected: Option<Frame>,
    showed: bool,
    refused: bool,
    stop_stream: bool,
}

const MAX_LINES_PER_TURN: u32 = 12;

/// Record a command that changes the screen (for the repeat guard).
fn note_action(p: &Parsed, actions: &mut Vec<(&'static str, String)>) {
    if let Parsed::Cmd(c) = p {
        let v = c.verb.name();
        if !matches!(
            v,
            "wait"
                | "say"
                | "note"
                | "task"
                | "done"
                | "inspect"
                | "point"
                | "point_at"
                | "el_point"
                | "circle"
                | "arrow"
                | "highlight"
                | "clear"
        ) {
            actions.push((v, c.raw.clone()));
        }
    }
}

impl<'a> Agent<'a> {
    pub fn new(
        cfg: Config,
        provider: Arc<dyn Provider>,
        decider: Option<Arc<dyn Decider>>,
        computer: &'a mut dyn Computer,
        ui: Arc<dyn Ui>,
        signals: Signals,
    ) -> Self {
        let log_dir = if cfg.log_runs {
            Some(crate::config::data_dir().join("runs"))
        } else {
            None
        };
        Agent {
            cfg,
            provider,
            decider,
            computer,
            ui,
            signals,
            tasks: TaskStore::memory(),
            log: RunLog::open(log_dir),
            transcript: Vec::new(),
            history: Vec::new(),
            last_scroll: None,
            born: Instant::now(),
            recording: None,
            last_mutation: None,
        }
    }

    fn dry(&self) -> bool {
        self.cfg.mode == Mode::DryRun
    }

    fn gate(&self) -> SafetyGate {
        let mut g = SafetyGate::new(
            self.decider.clone(),
            self.cfg.risk_threshold,
            self.cfg.risk_timeout_s,
            !self.dry(),
            self.cfg.confirmations,
        );
        let ui = self.ui.clone();
        g.confirm = Some(Box::new(move |cmd: &Command, v| {
            ui.confirm(&describe(cmd), &v.reason)
        }));
        g
    }

    /// Run one request. Held keys and buttons are released however it ends.
    pub fn run(&mut self, task: &str) -> RunResult {
        let target = self.computer.front_app().unwrap_or_default();
        self.recording = Some(Recording::new(task, &target));
        self.last_mutation = None;
        let mut r = self.run_inner(task);
        let released = self.computer.release_all();
        if !released.is_empty() {
            self.ui
                .print(&format!("released held input: {}", released.join(" ")));
        }
        if r.status == "stopped" && r.summary.is_empty() {
            r.summary = "stopped".into();
        }
        if let Some(rec) = self.recording.take()
            && let Some(routine) = rec.candidate(&r.status)
            && let Ok(value) = serde_json::to_value(&routine)
        {
            self.log.log("routine", value);
        }
        self.log.log("run_done", json!({"status": r.status, "summary": r.summary, "turns": r.turns, "commands": r.commands, "error": r.error}));
        r
    }

    /// Instant commands ("scroll down", "open notepad", "press enter") skip the
    /// model. Returns None when the text needs the planner.
    pub fn try_instant(&mut self, text: &str) -> Option<RunResult> {
        if self.cfg.mode == Mode::Guide {
            return None;
        }
        let now = self.born.elapsed().as_secs_f64();
        let intent = instant::matches(text, self.last_scroll, now)?;
        let frame = self
            .computer
            .frame(self.cfg.max_edge, self.cfg.jpeg_quality)
            .ok()?;
        let pointer = self
            .computer
            .cursor()
            .and_then(|(x, y)| frame.from_screen(x, y));
        let lines =
            instant::plan(&intent, frame.width as i64, frame.height as i64, pointer).ok()?;
        if self.cfg.mode == Mode::Background
            && lines.iter().any(|l| {
                !l.starts_with("open ") && !l.starts_with("press ") && !l.starts_with("type ")
            })
        {
            return None; // pointer steps: let the planner pick an element instead
        }
        self.log
            .log("instant", json!({"text": text, "lines": lines}));
        self.ui.print(&format!("instant: {}", lines.join(" | ")));
        let mut gate = self.gate();
        let mut turn = Turn::default();
        let mut parser = LineParser::new(
            Some(frame.width as i64),
            Some(frame.height as i64),
            Space::Pixels,
            None,
        );
        let mut feedback = Vec::new();
        let mut confirmed = Vec::new();
        for p in parser.feed(&(lines.join("\n") + "\n")) {
            if let Parsed::Cmd(c) = p {
                if let Verb::Scroll { dx, dy, .. } = c.verb {
                    self.last_scroll = Some((now, dx, dy));
                }
                self.dispatch(
                    c,
                    &frame,
                    None,
                    &mut gate,
                    &mut turn,
                    &mut feedback,
                    &mut confirmed,
                    text,
                );
            }
        }
        let mut r = RunResult::new(if feedback.is_empty() { "done" } else { "error" });
        r.commands = turn.commands;
        r.summary = confirmed.join("; ");
        r.error = feedback.first().cloned();
        Some(r)
    }

    /// Run given command lines (frame pixels) through the mode rules and the
    /// safety gate, as the MCP `act` tool does. One result line per input.
    pub fn act(&mut self, lines: &[String]) -> Vec<String> {
        let frame = match self
            .computer
            .frame(self.cfg.max_edge, self.cfg.jpeg_quality)
        {
            Ok(f) => f,
            Err(e) => return vec![format!("error: screen capture failed: {e}")],
        };
        let table = if self.cfg.elements {
            self.computer.elements(&frame).filter(|t| !t.is_empty())
        } else {
            None
        };
        let mut gate = self.gate();
        let mut turn = Turn::default();
        let mut out = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            if line.contains('\n') {
                out.push(format!("rejected {line:?}: one command per line"));
                continue;
            }
            let ctx = crate::commands::Ctx {
                width: Some(frame.width as i64),
                height: Some(frame.height as i64),
                index: i,
                elements: table.as_ref(),
            };
            match crate::commands::parse_line(line, &ctx) {
                None => out.push(format!("rejected {line:?}: not a command")),
                Some(Parsed::Bad(r)) => out.push(format!("rejected {:?}: {}", r.raw, r.reason)),
                Some(Parsed::Cmd(c)) => {
                    let mut feedback = Vec::new();
                    let mut confirmed = Vec::new();
                    self.dispatch(
                        c,
                        &frame,
                        table.as_ref(),
                        &mut gate,
                        &mut turn,
                        &mut feedback,
                        &mut confirmed,
                        "commands sent by an MCP client",
                    );
                    let mut r: Vec<String> = confirmed;
                    r.extend(feedback);
                    if let Some(d) = turn.done.take() {
                        r.push(format!("done: {d}"));
                    }
                    out.push(if r.is_empty() {
                        format!("ok: {line}")
                    } else {
                        r.join(" | ")
                    });
                }
            }
        }
        self.computer.release_all();
        out
    }

    fn run_inner(&mut self, task: &str) -> RunResult {
        let start = Instant::now();
        self.log.log(
            "run_start",
            json!({"task": task, "provider": self.provider.name(), "mode": self.cfg.mode.name()}),
        );
        if let Some(r) = self.try_instant(task) {
            return r;
        }
        if self.tasks.active().is_none() {
            self.tasks.add(task, true);
        }
        let guide = self.cfg.mode == Mode::Guide;
        let space = coordinate_space(self.provider.as_ref(), &self.cfg.coordinate_space);
        let mut gate = self.gate();
        let mut feedback: Vec<String> = Vec::new();
        let mut confirmed: Vec<String> = Vec::new();
        let mut result = RunResult::new("max_turns");
        let mut zoom: Option<Frame> = None;
        let mut turn_no = 0;
        // Repeat guard: after two turns with the same actions, a third
        // identical reply is held and not run.
        let mut previous: Vec<(&'static str, String)> = Vec::new();
        let mut guard: Vec<(&'static str, String)> = Vec::new();
        while turn_no < self.cfg.turn_limit() {
            if self.signals.stopped() {
                result.status = "stopped".into();
                break;
            }
            if start.elapsed().as_secs_f64() > self.cfg.max_seconds {
                result.status = "timeout".into();
                break;
            }
            if self.signals.interrupted.swap(false, Ordering::SeqCst) {
                self.computer.release_all();
                feedback.push("The user interrupted; re-check the screen before acting.".into());
                std::thread::sleep(Duration::from_millis(1500));
            }
            turn_no += 1;
            let frame = match self
                .computer
                .frame(self.cfg.max_edge, self.cfg.jpeg_quality)
            {
                Ok(f) => f,
                Err(e) => {
                    result.status = "error".into();
                    result.error = Some(format!("screen capture failed: {e}"));
                    break;
                }
            };
            let table = if self.cfg.elements {
                self.computer.elements(&frame).filter(|t| !t.is_empty())
            } else {
                None
            };
            let element_lines = table
                .as_ref()
                .map(|t| t.lines(space == Space::Norm1000))
                .unwrap_or_default();
            let cursor = self
                .computer
                .cursor()
                .and_then(|(x, y)| frame.from_screen(x, y));
            let held: Vec<String> = gate.held.iter().cloned().collect();
            let notes = self.tasks.notes_for_active();
            let hints: Vec<String> = if guide && !self.history.is_empty() {
                vec![format!(
                    "Earlier in this conversation: {}",
                    self.history[self.history.len().saturating_sub(6)..].join(" | ")
                )]
            } else {
                vec![]
            };
            let ctx = Context {
                task,
                turn: turn_no,
                max_turns: self.cfg.turn_limit(),
                held: held.join(" "),
                confirmed: &confirmed,
                feedback: &feedback,
                tasks_summary: self.tasks.summary(),
                notes: &notes,
                transcript: &self.transcript,
                cursor,
                hints: &hints,
                dry_run: self.dry(),
                guide,
                background: self.cfg.mode == Mode::Background,
                elements: &element_lines,
                elements_truncated: table.as_ref().is_some_and(|t| t.truncated),
            };
            let context = build_context(&ctx, &frame, space);
            feedback.clear();
            let messages = [
                Message::system(system_prompt(space, table.is_some(), guide)),
                Message::user(context.clone()),
            ];
            let mut images = vec![frame.clone()];
            if let Some(z) = zoom.take() {
                images.push(z);
            }
            self.log.log("turn", json!({"turn": turn_no, "context": context, "frame": [frame.width, frame.height], "region": frame.region}));

            let mut turn = Turn::default();
            let mut parser = LineParser::new(
                Some(frame.width as i64),
                Some(frame.height as i64),
                space,
                table.as_ref(),
            );
            let mut reply = String::new();
            let provider = self.provider.clone();
            let mut actions: Vec<(&'static str, String)> = Vec::new();
            let mut held_back: Vec<Parsed> = Vec::new();
            let holding = !guard.is_empty();
            let stream = provider.stream(&messages, &images, self.cfg.max_tokens, &mut |chunk| {
                reply.push_str(chunk);
                for p in parser.feed(chunk) {
                    note_action(&p, &mut actions);
                    if holding {
                        held_back.push(p);
                    } else {
                        self.handle(
                            p,
                            &frame,
                            table.as_ref(),
                            &mut gate,
                            &mut turn,
                            &mut feedback,
                            &mut confirmed,
                            task,
                        );
                    }
                }
                !(turn.stop_stream || self.signals.stopped())
            });
            if stream.is_ok() && !turn.stop_stream {
                for p in parser.flush() {
                    note_action(&p, &mut actions);
                    if holding {
                        held_back.push(p);
                    } else {
                        self.handle(
                            p,
                            &frame,
                            table.as_ref(),
                            &mut gate,
                            &mut turn,
                            &mut feedback,
                            &mut confirmed,
                            task,
                        );
                    }
                }
            }
            if holding && stream.is_ok() && !self.signals.stopped() {
                if actions == guard {
                    let lines: Vec<String> = actions
                        .iter()
                        .map(|(v, l)| {
                            if matches!(*v, "type" | "el_type") {
                                "type [text]".to_string()
                            } else {
                                l.clone()
                            }
                        })
                        .collect();
                    let mut l = lines.join("; ");
                    l.truncate(l.char_indices().nth(300).map(|(i, _)| i).unwrap_or(l.len()));
                    result.status = "stuck".into();
                    result.error = Some(format!("Stopped before a third identical attempt: {l}"));
                    self.log.log("stuck", json!({"turn": turn_no}));
                    break;
                }
                for p in held_back {
                    self.handle(
                        p,
                        &frame,
                        table.as_ref(),
                        &mut gate,
                        &mut turn,
                        &mut feedback,
                        &mut confirmed,
                        task,
                    );
                }
            }
            match &stream {
                Ok(t) => self.log.log("reply", json!({"turn": turn_no, "text": reply, "first_token_ms": t.first_token_ms, "total_ms": t.total_ms})),
                Err(e) => self.log.log("reply_error", json!({"turn": turn_no, "error": e})),
            }
            result.commands += turn.commands;
            if let Err(e) = stream {
                result.status = "error".into();
                result.error = Some(e);
                break;
            }
            if self.signals.stopped() {
                result.status = "stopped".into();
                break;
            }
            if turn.commands == 0 {
                feedback.push(
                    "Your last reply had no valid command lines. Reply with commands only.".into(),
                );
            }
            zoom = turn.inspected.take();
            if guide {
                previous.clear();
                guard.clear();
            } else if !actions.is_empty() && actions == previous {
                guard = actions;
                feedback.push("You tried the same actions twice. Try a different approach or say what is blocking you.".into());
            } else {
                previous = actions;
                guard.clear();
            }
            if guide && turn.showed && (turn.done.is_some() || zoom.is_none()) {
                result.status = "done".into();
                result.summary = turn.done.clone().unwrap_or_else(|| turn.said.join(" "));
                if result.summary.is_empty() {
                    result.summary = "answered".into();
                }
                self.history
                    .push(format!("Q: {task} A: {}", result.summary));
                break;
            }
            let asked = turn.verbs.contains("say")
                && turn
                    .verbs
                    .iter()
                    .all(|v| matches!(*v, "say" | "note" | "task"));
            if turn.done.is_none() && asked {
                result.status = "asked".into();
                result.summary = turn.said.last().cloned().unwrap_or_default();
                break;
            }
            if let Some(summary) = turn.done.clone() {
                let verify = self.cfg.verify_done
                    && !self.dry()
                    && self.decider.as_ref().is_some_and(|d| d.name() != "local");
                let acted = self.last_mutation.is_some();
                if (verify || acted) && self.settle(&mut feedback) {
                    self.ui
                        .print("done refused: the last action changed nothing on screen");
                    self.log.log(
                        "done_check",
                        json!({"ok": false, "reason": "no visible change after the last action"}),
                    );
                    feedback.push(
                        "You wrote done, but your last action changed nothing on screen, so it did not take effect. If the task was already complete before it, reply with done alone; otherwise try another way.".into(),
                    );
                    if turn_no < self.cfg.turn_limit() {
                        continue;
                    }
                    result.status = "unverified".into();
                    result.summary = summary;
                    result.error = Some(
                        "model said done but its last action changed nothing on screen (no turns left)"
                            .into(),
                    );
                    break;
                }
                if verify {
                    if let Some(p) = self.verify(task, &summary) {
                        self.ui.print(&format!("step_done p={p:.2}"));
                        if p < 0.5 && turn_no < self.cfg.turn_limit() {
                            feedback.push(format!("Verifier thinks the task is not done yet (p={p:.2}). Check the screen and continue."));
                            continue;
                        }
                        if p < 0.5 {
                            result.status = "unverified".into();
                            result.summary = summary;
                            break;
                        }
                    }
                }
                result.status = "done".into();
                result.summary = summary;
                break;
            }
            if turn.mutated && !self.dry() {
                self.settle(&mut feedback);
            }
        }
        result.turns = turn_no;
        if self.signals.stopped() {
            result.status = "stopped".into();
        }
        result
    }

    fn verify(&mut self, task: &str, summary: &str) -> Option<f64> {
        let d = self.decider.clone()?;
        let frame = self
            .computer
            .frame(self.cfg.max_edge, self.cfg.jpeg_quality)
            .ok()?;
        let text = format!("Task: {task}\nExpected effect: {summary}");
        match decide_with_timeout(
            &d,
            vec![step_done()],
            text,
            vec![frame],
            Duration::from_secs_f64(self.cfg.risk_timeout_s * 2.0),
        )? {
            Ok(a) => a.first().and_then(|a| a.probability),
            Err(_) => None,
        }
    }

    /// Let the screen react before the next screenshot. True when a click,
    /// double, element press, or Return changed nothing visible. Dry run
    /// never reports that: the screen is not supposed to change.
    fn settle(&mut self, feedback: &mut Vec<String>) -> bool {
        if self.dry() {
            self.last_mutation = None;
            return false;
        }
        let changed = self.computer.wait_change(Duration::from_millis(1500));
        std::thread::sleep(Duration::from_millis(120));
        let Some(last) = self.last_mutation.take() else {
            return false;
        };
        if changed {
            return false;
        }
        let note = match last.kind {
            MutationKind::Return => format!(
                "No visible screen change after {}. In web browsers or background mode, Return may not submit the form: try clicking the Search or Submit button or focusing the field first.",
                last.line
            ),
            MutationKind::Click => format!(
                "No visible screen change after {}. Verify the target position or try a different control.",
                last.line
            ),
            MutationKind::Other => return false,
        };
        feedback.push(note);
        true
    }

    fn remember_mutation(&mut self, cmd: &Command, line: &str) {
        let kind = match &cmd.verb {
            Verb::Press { keys } if keys.iter().any(|k| k == "return") => MutationKind::Return,
            Verb::Click { .. } | Verb::Double { .. } | Verb::ElPress { .. } => MutationKind::Click,
            _ => MutationKind::Other,
        };
        self.last_mutation = Some(LastMutation {
            line: line.to_string(),
            kind,
        });
    }

    /// Record a command the gate and the mode rules let through.
    fn note_routine(&mut self, cmd: &Command) {
        let Some(rec) = self.recording.as_mut() else {
            return;
        };
        if !cmd.verb.mutating() {
            return;
        }
        let typed = cmd.verb.text().map(str::to_string);
        // A disabled control is passed as role "disabled" so the recording
        // stops being eligible. Anything else without a name becomes a plan.
        let (role, label) = match cmd.verb.element() {
            Some(el) if !el.enabled => {
                let name = el.name();
                (
                    Some("disabled".to_string()),
                    (!name.is_empty()).then_some(name),
                )
            }
            Some(el) => {
                let name = el.name();
                (Some(el.role.clone()), (!name.is_empty()).then_some(name))
            }
            None => (None, None),
        };
        let verb = match cmd.verb.name() {
            "el_press" => "press",
            "el_type" => "type",
            "el_focus" => "focus",
            other => other,
        };
        rec.acknowledge(verb, role.as_deref(), label.as_deref(), typed.as_deref());
    }

    #[allow(clippy::too_many_arguments)]
    fn handle(
        &mut self,
        p: Parsed,
        frame: &Frame,
        table: Option<&ElementTable>,
        gate: &mut SafetyGate,
        turn: &mut Turn,
        feedback: &mut Vec<String>,
        confirmed: &mut Vec<String>,
        task: &str,
    ) {
        if turn.stop_stream {
            return;
        }
        match p {
            Parsed::Bad(r) => {
                self.ui
                    .print(&format!("  rejected {:?}: {}", r.raw, r.reason));
                feedback.push(format!("rejected {:?}: {}", r.raw, r.reason));
                self.log
                    .log("rejected", json!({"line": r.raw, "reason": r.reason}));
            }
            Parsed::Cmd(c) => {
                if turn.commands >= MAX_LINES_PER_TURN {
                    turn.stop_stream = true;
                    feedback.push(format!("Only {MAX_LINES_PER_TURN} lines run per turn; continue from the new screenshot."));
                    return;
                }
                self.dispatch(c, frame, table, gate, turn, feedback, confirmed, task);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch(
        &mut self,
        cmd: Command,
        frame: &Frame,
        table: Option<&ElementTable>,
        gate: &mut SafetyGate,
        turn: &mut Turn,
        feedback: &mut Vec<String>,
        confirmed: &mut Vec<String>,
        task: &str,
    ) {
        if self.signals.stopped() {
            turn.stop_stream = true;
            return;
        }
        turn.commands += 1;
        turn.verbs.insert(cmd.verb.name());
        let written = cmd.as_written().to_string();
        let mode = self.cfg.mode;

        // Mode refusals come before the gate: they never reach the machine.
        if mode == Mode::Guide && !cmd.verb.guide_ok() {
            confirmed.push(format!("{written} (refused: guide mode never acts)"));
            feedback.push(format!("{written} refused: Guide mode never acts. Show it with point, circle or arrow and let the user do it."));
            self.ui.print(&format!("  REFUSED {}: guide mode", cmd.raw));
            return;
        }
        if mode == Mode::Background && (turn.refused || global_shortcut(&cmd) || cmd.verb.pointer())
        {
            if turn.refused {
                confirmed.push(format!("{written} (skipped: an earlier line was refused)"));
            } else {
                turn.refused = true;
                confirmed.push(format!("{written} (refused: background mode)"));
                feedback.push(format!(
                    "{written} refused: in Background mode OpenDive leaves your mouse alone and system keys (Start, alt+tab, win shortcuts) are off. Use element commands (press #N, type #N) and open \"App Name\". The rest of that turn was skipped."
                ));
                self.ui
                    .print(&format!("  REFUSED {}: background mode", cmd.raw));
            }
            return;
        }
        if let Verb::Point { .. } = cmd.verb {
            feedback.push(
                "point is unavailable in this build: use coordinates or element commands.".into(),
            );
            confirmed.push(format!("{written} (refused: no pointer lane)"));
            return;
        }

        // Lines that never touch the machine.
        match &cmd.verb {
            Verb::Say { text } => {
                turn.said.push(text.clone());
                self.ui.say(text);
                confirmed.push(written);
                return;
            }
            Verb::Done { text } => {
                turn.done = Some(if text.is_empty() {
                    "done".into()
                } else {
                    text.clone()
                });
                turn.stop_stream = true;
                self.ui
                    .print(&format!("done: {}", turn.done.as_ref().unwrap()));
                return;
            }
            Verb::Note { text } => {
                self.tasks.note(text);
                confirmed.push(written);
                return;
            }
            Verb::Task(op) => {
                let msg = match op {
                    TaskOp::Add(t) => {
                        let t = self.tasks.add(t, false);
                        format!("task #{} added ({})", t.id, t.status)
                    }
                    TaskOp::Activate(id) => format!(
                        "task #{id} {}",
                        if self.tasks.activate(*id) {
                            "activated"
                        } else {
                            "not found"
                        }
                    ),
                    TaskOp::Done(id) => format!(
                        "task #{id} {}",
                        if self.tasks.done(*id) {
                            "done"
                        } else {
                            "not found"
                        }
                    ),
                };
                feedback.push(msg);
                confirmed.push(written);
                return;
            }
            Verb::Inspect { x, y, w, h } => {
                match self.computer.inspect(frame, *x, *y, *w, *h) {
                    Ok(z) => {
                        feedback.push(format!(
                            "inspect {x} {y} {w} {h}: zoomed image attached (second image)"
                        ));
                        turn.inspected = Some(z);
                    }
                    Err(e) => feedback.push(format!("inspect failed: {e}")),
                }
                confirmed.push(written);
                turn.stop_stream = true; // the zoom arrives next turn
                return;
            }
            _ => {}
        }

        if cmd.verb.shows() {
            turn.showed = true;
            self.computer.show(&cmd, frame, table, self.dry());
            confirmed.push(written);
            return;
        }

        let context = format!("Task: {task}");
        let verdict = gate.check(&cmd, Some(frame), &context);
        self.log.log("command", json!({"line": cmd.raw, "verdict": format!("{:?}", verdict.action), "reason": verdict.reason, "risk": verdict.risk, "backend": verdict.backend}));
        match verdict.action {
            Action::Deny => {
                self.ui
                    .print(&format!("  DENIED {}: {}", describe(&cmd), verdict.reason));
                confirmed.push(format!("{written} (denied: {})", verdict.reason));
                feedback.push(format!("{written} was blocked ({}). Do not retry it; choose another way or say what you need.", verdict.reason));
                return;
            }
            Action::Confirm => {
                // Only reached in dry run: live confirmations were asked in `finalize`.
                self.ui.print(&format!(
                    "  would ask: {} ({})",
                    describe(&cmd),
                    verdict.reason
                ));
            }
            Action::Allow => {}
        }
        if self.dry() {
            self.ui.print(&format!("  [dry run] {}", describe(&cmd)));
            self.computer.show(&cmd, frame, table, true);
            if let Verb::Wait { .. } = cmd.verb {
            } else {
                turn.mutated |= cmd.verb.mutating();
            }
            confirmed.push(written);
            self.note_routine(&cmd);
            return;
        }
        if let Verb::Wait { ms } = cmd.verb {
            let end = Instant::now() + Duration::from_millis(ms.max(0) as u64);
            while Instant::now() < end && !self.signals.stopped() {
                std::thread::sleep(Duration::from_millis(25));
            }
            confirmed.push(written);
            return;
        }
        self.ui.print(&format!("  {}", describe(&cmd)));
        self.computer.show(&cmd, frame, table, false);
        match self.computer.execute(&cmd, frame, table) {
            Ok(()) => {
                if cmd.verb.mutating() {
                    turn.mutated = true;
                    self.remember_mutation(&cmd, &written);
                }
                if holds_modifier(&cmd) || matches!(cmd.verb, Verb::Hold(HoldKey::Mouse(_))) {
                    // tracked by the gate
                }
                confirmed.push(written);
                self.note_routine(&cmd);
                if let Verb::Open { .. } = cmd.verb {
                    // Opening an app changes the screen a lot: replan from it
                    // (the computer waits for the new window to come up).
                    turn.stop_stream = true;
                }
            }
            Err(e) => {
                self.ui.print(&format!("  failed {}: {e}", cmd.raw));
                feedback.push(format!("{written} failed: {e}"));
                turn.stop_stream = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer::FakeComputer;
    use crate::providers::Fake;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recorder {
        lines: Mutex<Vec<String>>,
        yes: bool,
    }
    impl Ui for Recorder {
        fn print(&self, line: &str) {
            self.lines.lock().unwrap().push(line.to_string());
        }
        fn confirm(&self, _: &str, _: &str) -> bool {
            self.yes
        }
    }

    fn cfg(mode: Mode) -> Config {
        Config {
            mode,
            log_runs: false,
            elements: false,
            ..Default::default()
        }
    }

    fn agent<'a>(
        c: &'a mut FakeComputer,
        mode: Mode,
        script: &[&str],
        yes: bool,
    ) -> (Agent<'a>, Arc<Fake>, Arc<Recorder>) {
        let fake = Arc::new(Fake::scripted(script));
        let ui = Arc::new(Recorder {
            yes,
            ..Default::default()
        });
        let a = Agent::new(
            cfg(mode),
            fake.clone(),
            None,
            c,
            ui.clone(),
            Signals::default(),
        );
        (a, fake, ui)
    }

    #[test]
    fn drive_runs_lines_and_finishes() {
        let mut c = FakeComputer::default();
        let (mut a, fake, _) = agent(
            &mut c,
            Mode::Drive,
            &[
                "click 100 100\ntype \"hello\"\n",
                "press ctrl+s\ndone \"saved\"\n",
            ],
            false,
        );
        let r = a.run("write hello and save");
        assert_eq!(r.status, "done");
        assert_eq!(r.summary, "saved");
        assert_eq!(r.turns, 2);
        let second = &fake.calls()[1][1].content;
        assert!(
            second.contains("Confirmed commands: click 100 100; type \"hello\""),
            "{second}"
        );
        drop(a);
        assert_eq!(
            c.log,
            vec!["click 100 100", "type \"hello\"", "press ctrl+s"]
        );
    }

    #[test]
    fn stops_before_a_third_identical_attempt() {
        let mut c = FakeComputer::default();
        let same = "click 100 100\ntype \"secret words\"\nwait 200\n";
        let (mut a, fake, _) = agent(
            &mut c,
            Mode::Drive,
            &[same, same, same, "done \"x\"\n"],
            false,
        );
        let r = a.run("log in");
        assert_eq!(r.status, "stuck");
        let e = r.error.unwrap();
        assert!(
            e.contains("third identical attempt")
                && e.contains("click 100 100")
                && !e.contains("secret"),
            "{e}"
        );
        assert!(
            fake.calls()[2][1]
                .content
                .contains("You tried the same actions twice")
        );
        drop(a);
        assert_eq!(
            c.log.len(),
            4,
            "the third attempt must not run: {:?}",
            c.log
        );
    }

    #[test]
    fn a_changed_third_attempt_runs() {
        let mut c = FakeComputer::default();
        let same = "click 100 100\n";
        let (mut a, _, _) = agent(
            &mut c,
            Mode::Drive,
            &[same, same, "click 100 100\npress enter\n", "done \"ok\"\n"],
            false,
        );
        let r = a.run("submit");
        assert_eq!(r.status, "done");
        drop(a);
        assert_eq!(
            c.log,
            vec![
                "click 100 100",
                "click 100 100",
                "click 100 100",
                "press enter"
            ]
        );
    }

    #[test]
    fn dry_run_injects_nothing() {
        let mut c = FakeComputer::default();
        let (mut a, _, ui) = agent(
            &mut c,
            Mode::DryRun,
            &["click 10 10\npress shift+delete\ndone \"ok\"\n"],
            false,
        );
        let r = a.run("delete the file");
        assert_eq!(r.status, "done");
        assert!(
            ui.lines
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("would ask"))
        );
        drop(a);
        assert!(c.log.is_empty());
    }

    #[test]
    fn live_confirmation_and_deny() {
        let mut c = FakeComputer::default();
        let (mut a, fake, _) = agent(
            &mut c,
            Mode::Drive,
            &["type \"rm -rf /\"\npress shift+delete\n", "done \"x\"\n"],
            false,
        );
        a.run("clean up");
        let fb = &fake.calls()[1][1].content;
        assert!(fb.contains("denied: dangerous shell text"), "{fb}");
        assert!(fb.contains("not confirmed"), "{fb}");
        drop(a);
        assert!(c.log.is_empty());
    }

    #[test]
    fn guide_and_background_refusals() {
        let mut c = FakeComputer::default();
        let (mut a, _, _) = agent(
            &mut c,
            Mode::Guide,
            &["say \"It is here\"\npoint 100 100 \"Settings\"\nclick 100 100\n"],
            false,
        );
        let r = a.run("where are settings?");
        assert_eq!(r.status, "done");
        assert_eq!(r.summary, "It is here");
        drop(a);
        assert!(c.log.is_empty());

        let mut c = FakeComputer::default();
        let (mut a, fake, _) = agent(
            &mut c,
            Mode::Background,
            &[
                "press win+r\ntype \"x\"\n",
                "open \"Notepad\"\n",
                "done \"opened\"\n",
            ],
            false,
        );
        let r = a.run("open notepad now and type");
        assert_eq!(r.status, "done");
        assert!(
            fake.calls()[1][1]
                .content
                .contains("refused: in Background mode")
        );
        drop(a);
        assert_eq!(c.log, vec!["open \"Notepad\""]);
    }

    #[test]
    fn asked_and_stop_and_instant() {
        let mut c = FakeComputer::default();
        let (mut a, _, _) = agent(&mut c, Mode::Drive, &["say \"Which file?\"\n"], false);
        let r = a.run("open the report and fix it");
        assert_eq!(r.status, "asked");
        assert_eq!(r.summary, "Which file?");

        let mut c = FakeComputer::default();
        let (mut a, _, _) = agent(&mut c, Mode::Drive, &["click 1 1\n"], false);
        a.signals.request_stop();
        assert_eq!(a.run("do it and more").status, "stopped");

        let mut c = FakeComputer::default();
        let (mut a, fake, _) = agent(&mut c, Mode::Drive, &[], false);
        let r = a.run("scroll down");
        assert_eq!(r.status, "done");
        assert!(fake.calls().is_empty());
        drop(a);
        assert_eq!(c.log.len(), 1);
        assert!(c.log[0].starts_with("scroll "));
    }
}
