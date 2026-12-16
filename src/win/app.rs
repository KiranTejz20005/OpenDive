//! The tray app: wires the hotkeys, microphone, speech to text, the agent
//! thread, live mode and the tray menu together. The UI runs on the main
//! thread; one controller thread owns the state; each task runs on its own
//! worker thread so Esc twice can always stop it.

use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::audio::Mic;
use super::computer::WinComputer;
use super::hook::{self, AGENT_ACTIVE, HookEvent};
use super::settings::{self, SettingsEvent, SettingsTab};
use super::shell;
use super::tts::Voice;
use super::ui::{self, MenuState, TrayCmd};
use crate::audio::{RATE, get_stt};
use crate::brain::{Agent, RunResult, Signals, Ui};
use crate::config::{Config, Mode, data_dir};
use crate::decide::get_decider;
use crate::live::run_live;
use crate::providers::{get_provider, warm};
use crate::theme;

enum Event {
    Tray(TrayCmd),
    Hook(HookEvent),
    Request(String),
    Done(RunResult),
    LiveEnded,
    KeySaved(String),
    ConfigSaved,
}

/// When the current run started, and whether its first real action was timed.
struct RunClock {
    started: Option<std::time::Instant>,
    noted: bool,
}

/// Status on the notch, replies spoken, confirmations in a Yes/No box.
pub struct AppUi {
    voice: Voice,
    speak: std::sync::atomic::AtomicBool,
    log: std::sync::Mutex<Option<std::fs::File>>,
    clock: std::sync::Mutex<RunClock>,
}

impl AppUi {
    fn new(speak: bool) -> Self {
        let dir = data_dir();
        let _ = std::fs::create_dir_all(&dir);
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("opendive.log"))
            .ok();
        AppUi {
            voice: Voice::start(),
            speak: speak.into(),
            log: std::sync::Mutex::new(log),
            clock: std::sync::Mutex::new(RunClock {
                started: None,
                noted: false,
            }),
        }
    }

    /// A new request: drop the previous "first action" caption and start the clock.
    fn begin_run(&self) {
        if let Ok(mut c) = self.clock.lock() {
            c.started = Some(std::time::Instant::now());
            c.noted = false;
        }
        ui::set_notch_first_action(None);
    }

    /// The first indented action or `instant:` line of this run, ignoring
    /// refusals and failures, stamps how long the run took to act.
    fn note_first_action(&self, line: &str) {
        if !theme::is_action_line(line) {
            return;
        }
        let ms = {
            let Ok(mut c) = self.clock.lock() else {
                return;
            };
            if c.noted {
                return;
            }
            let Some(t0) = c.started else {
                return;
            };
            c.noted = true;
            t0.elapsed().as_millis()
        };
        ui::set_notch_first_action(Some(&theme::first_action_label(ms)));
    }
}

impl Ui for AppUi {
    fn print(&self, line: &str) {
        self.note_first_action(line);
        ui::overlay_status(line);
        if let Ok(mut g) = self.log.lock()
            && let Some(f) = g.as_mut()
        {
            use std::io::Write;
            let _ = writeln!(f, "{}", crate::config::redact(line));
        }
    }
    fn say(&self, text: &str) {
        ui::overlay_status(text);
        if self.speak.load(Ordering::SeqCst) {
            self.voice.say(text);
        }
    }
    fn confirm(&self, what: &str, reason: &str) -> bool {
        ui::confirm(what, reason)
    }
}

struct App {
    cfg: Config,
    ui: Arc<AppUi>,
    signals: Signals,
    events: Sender<Event>,
    busy: bool,
    mic: Option<Mic>,
    mic_rx: Option<Receiver<Vec<i16>>>,
    live: Option<(Mic, Signals)>,
    /// One computer for every task: its UI Automation worker, COM set-up and
    /// loaded proxies carry over, so a request doesn't start them again.
    computer: Shared,
}

type Shared = Arc<Mutex<Option<WinComputer>>>;

/// Run `f` with the shared computer, set up for this task, and give its
/// screenshot memory back afterwards.
fn with_computer<R>(shared: &Shared, cfg: &Config, f: impl FnOnce(&mut WinComputer) -> R) -> R {
    let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
    let c = match guard.as_mut() {
        Some(c) => {
            c.begin(cfg.private_mode, cfg.elements, cfg.change_threshold);
            c
        }
        None => guard.insert(WinComputer::new(
            cfg.private_mode,
            cfg.elements,
            cfg.change_threshold,
        )),
    };
    let r = f(c);
    c.idle();
    r
}

impl App {
    fn menu(&self) {
        ui::set_menu_state(MenuState {
            mode: self.cfg.mode,
            live: self.live.is_some(),
            speak: self.cfg.speak,
            private: self.cfg.private_mode,
        });
    }

    fn save(&self) {
        if let Err(e) = self.cfg.save() {
            self.ui.print(&format!("Could not save settings: {e}"));
        }
        ui::set_notch_provider(&self.cfg.provider);
        self.menu();
    }

    fn request(&mut self, text: String) {
        if self.busy {
            self.ui
                .print("Still working on the last request. Esc twice stops it.");
            return;
        }
        if self.live.is_some() {
            self.ui.print("Live mode is on; just say it.");
            return;
        }
        if let Some(e) = self.cfg.missing_key() {
            self.ui.print(&e);
            return;
        }
        if self.cfg.mode == Mode::DryRun {
            self.ui.print(
                "Dry run: OpenDive shows what it would do but won't click or type. Pick Drive in the tray menu to let it act.",
            );
        }
        self.busy = true;
        self.ui.begin_run();
        ui::overlay_working(true);
        self.signals.reset();
        let cfg = self.cfg.clone();
        let ui: Arc<dyn Ui> = self.ui.clone();
        let signals = self.signals.clone();
        let events = self.events.clone();
        let shared = self.computer.clone();
        std::thread::spawn(move || {
            let result = match get_provider(&cfg.provider, &cfg) {
                Err(e) => RunResult {
                    status: "error".into(),
                    summary: e.clone(),
                    turns: 0,
                    commands: 0,
                    error: Some(e),
                },
                Ok(p) => {
                    let decider = get_decider(&cfg.decider, &cfg).ok();
                    with_computer(&shared, &cfg.clone(), |computer| {
                        AGENT_ACTIVE.store(true, Ordering::SeqCst);
                        let r = Agent::new(cfg, Arc::from(p), decider, computer, ui, signals)
                            .run(&text);
                        AGENT_ACTIVE.store(false, Ordering::SeqCst);
                        r
                    })
                }
            };
            let _ = events.send(Event::Done(result));
        });
    }

    fn talk_down(&mut self) {
        if self.live.is_some() || self.mic.is_some() {
            return;
        }
        if self.busy {
            // Talking over a running task stops it, like the Mac app.
            self.signals.request_stop();
        }
        self.ui.voice.hush();
        // Open the model and speech-to-text connections while the person talks.
        warm(&self.cfg);
        match Mic::start() {
            Ok((m, rx)) => {
                self.mic = Some(m);
                self.mic_rx = Some(rx);
                ui::overlay_listening(true);
            }
            Err(e) => self.ui.print(&e),
        }
    }

    fn talk_up(&mut self) {
        let (Some(m), Some(rx)) = (self.mic.take(), self.mic_rx.take()) else {
            return;
        };
        m.stop();
        ui::overlay_listening(false);
        let samples: Vec<i16> = rx.try_iter().flatten().collect();
        if samples.len() < RATE as usize * 3 / 10 {
            self.ui.print("Hold Ctrl+Space while you talk.");
            return;
        }
        let cfg = self.cfg.clone();
        let ui = self.ui.clone();
        let events = self.events.clone();
        ui.print("Transcribing…");
        std::thread::spawn(move || {
            match get_stt(&cfg.stt, &cfg).and_then(|s| s.transcribe(&samples)) {
                Ok(t) if !t.trim().is_empty() => {
                    let _ = events.send(Event::Request(t.trim().to_string()));
                }
                Ok(_) => ui.print("I didn't catch that."),
                Err(e) => ui.print(&format!("Speech to text failed: {e}")),
            }
        });
    }

    fn toggle_live(&mut self) {
        if let Some((mic, sig)) = self.live.take() {
            sig.request_stop();
            mic.stop();
            ui::overlay_listening(false);
            self.ui.print("Live mode off.");
            self.menu();
            return;
        }
        if self.busy {
            self.ui.print("Finish or stop the current request first.");
            return;
        }
        let stt = match get_stt(&self.cfg.stt, &self.cfg) {
            Ok(s) => s,
            Err(e) => {
                return self
                    .ui
                    .print(&format!("Live mode needs speech to text: {e}"));
            }
        };
        let provider = match get_provider(&self.cfg.provider, &self.cfg) {
            Ok(p) => Arc::from(p),
            Err(e) => return self.ui.print(&e),
        };
        let (mic, rx) = match Mic::start() {
            Ok(x) => x,
            Err(e) => return self.ui.print(&e),
        };
        let sig = Signals::default();
        let cfg = self.cfg.clone();
        let ui: Arc<dyn Ui> = self.ui.clone();
        let decider = get_decider(&cfg.decider, &cfg).ok();
        let quit = sig.clone();
        let events = self.events.clone();
        let shared = self.computer.clone();
        std::thread::spawn(move || {
            with_computer(&shared, &cfg.clone(), |computer| {
                run_live(cfg, rx, stt, provider, decider, computer, ui, quit);
            });
            let _ = events.send(Event::LiveEnded);
        });
        ui::overlay_listening(true);
        self.live = Some((mic, sig));
        self.menu();
    }

    fn open_settings_window(&self, tab: SettingsTab) {
        let events = self.events.clone();
        settings::open_settings(
            tab,
            Box::new(move |ev: SettingsEvent| match ev {
                SettingsEvent::KeySaved(vendor) => {
                    let _ = events.send(Event::KeySaved(vendor));
                }
                SettingsEvent::ConfigSaved => {
                    let _ = events.send(Event::ConfigSaved);
                }
                SettingsEvent::OpenConfig => {
                    let p = Config::path();
                    if !p.exists() {
                        let _ = Config::default().save();
                    }
                    shell::open_path(&p.to_string_lossy());
                }
                SettingsEvent::OpenLogs => {
                    let d = data_dir().join("runs");
                    let _ = std::fs::create_dir_all(&d);
                    shell::open_path(&d.to_string_lossy());
                }
            }),
        );
    }

    fn set_key(&self) {
        self.open_settings_window(SettingsTab::ApiKeys);
    }

    /// After a key is saved, move the planner and speech to text onto a
    /// service that has a key, so a new key works at once.
    fn key_saved(&mut self, vendor: &str) {
        let notes = self.cfg.auto_pick();
        warm(&self.cfg);
        if notes.is_empty() {
            self.ui.print(&format!("Saved the {vendor} key."));
        } else {
            self.ui.print(&notes.join(" "));
            self.save();
        }
    }

    fn onboard(&mut self) {
        if self.cfg.onboarded {
            return;
        }
        ui::info(
            "Welcome to OpenDive",
            "OpenDive lives in the tray (bottom right).\n\n\
             The notch at the top is how you type or talk. Ctrl+Space still talks. Esc twice stops.\n\n\
             It starts in Dry run: it shows on screen what it would do and never clicks or types.\n\
             Switch to Drive in the tray menu when you're ready.\n\n\
             Screenshots of your screen and your request go to the model service you choose.",
        );
        if self.cfg.missing_key().is_some()
            && ui::yes_no(
                "OpenDive",
                "Add an API key now? You can test it in the same window.",
            )
        {
            let _ = self.events.send(Event::Tray(TrayCmd::SetKey));
        }
        self.cfg.onboarded = true;
        self.save();
    }
}

/// Run the tray app until Quit. Returns the process exit code.
pub fn run(mut cfg: Config) -> i32 {
    super::dpi_aware();
    let picked = cfg.auto_pick();
    if !picked.is_empty() {
        let _ = cfg.save();
    }
    let (tx, rx) = channel::<Event>();
    let signals = Signals::default();

    let (tray_tx, tray_rx) = channel::<TrayCmd>();
    let fwd = tx.clone();
    std::thread::spawn(move || {
        for c in tray_rx {
            if fwd.send(Event::Tray(c)).is_err() {
                break;
            }
        }
    });
    let (hook_tx, hook_rx) = channel::<HookEvent>();
    let fwd = tx.clone();
    std::thread::spawn(move || {
        for h in hook_rx {
            if fwd.send(Event::Hook(h)).is_err() {
                break;
            }
        }
    });
    let hook_ok = hook::start(signals.clone(), hook_tx);

    let ui = Arc::new(AppUi::new(cfg.speak));
    let mut app = App {
        cfg,
        ui,
        signals,
        events: tx,
        busy: false,
        mic: None,
        mic_rx: None,
        live: None,
        computer: Arc::new(Mutex::new(None)),
    };
    app.menu();
    // Connections and UI Automation get ready while the person reads the notch.
    warm(&app.cfg);
    {
        let shared = app.computer.clone();
        let cfg = app.cfg.clone();
        std::thread::spawn(move || {
            let c = WinComputer::new(cfg.private_mode, cfg.elements, cfg.change_threshold);
            c.warm();
            let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
            if g.is_none() {
                *g = Some(c);
            }
        });
    }
    std::thread::spawn(move || {
        ui::set_notch_provider(&app.cfg.provider);
        std::thread::sleep(Duration::from_millis(300));
        app.onboard();
        if !picked.is_empty() {
            app.ui.print(&picked.join(" "));
            std::thread::sleep(Duration::from_secs(3));
        }
        app.ui.print(&match (app.cfg.missing_key(), app.cfg.mode) {
            (Some(e), _) => e,
            (None, Mode::DryRun) => "OpenDive is ready in Dry run: it shows but won't click. Pick Drive in the tray menu to let it act.".to_string(),
            _ => "OpenDive is ready. Ctrl+Space to talk.".to_string(),
        });
        if !hook_ok {
            app.ui.print("Windows refused the keyboard hook: Ctrl+Space and Esc twice won't work, and I won't act. Restart OpenDive.");
        }
        for ev in rx {
            match ev {
                Event::Request(t) => {
                    app.ui.print(&format!("“{t}”"));
                    app.request(t)
                }
                Event::Done(r) => {
                    app.busy = false;
                    ui::overlay_working(false);
                    let line = if r.summary.is_empty() {
                        r.status.clone()
                    } else {
                        r.summary.clone()
                    };
                    app.ui.print(&line);
                    ui::overlay_clear();
                }
                Event::LiveEnded => {}
                Event::Hook(HookEvent::TalkDown) => app.talk_down(),
                Event::Hook(HookEvent::TalkUp) => app.talk_up(),
                Event::Hook(HookEvent::Stop) | Event::Tray(TrayCmd::Stop) => {
                    app.signals.request_stop();
                    app.ui.voice.hush();
                    ui::overlay_clear();
                    if app.busy {
                        app.ui.print("Stopping…");
                    }
                }
                Event::Tray(TrayCmd::FocusNotch) => ui::focus_notch(),
                Event::Tray(TrayCmd::Submit(text)) => {
                    app.ui.print(&format!("“{text}”"));
                    app.request(text);
                }
                Event::Tray(TrayCmd::ToggleTalk) => {
                    if app.mic.is_some() {
                        app.talk_up();
                    } else {
                        app.talk_down();
                    }
                }
                Event::Tray(TrayCmd::SetProvider(spec)) => {
                    app.cfg.provider = spec;
                    app.save();
                    warm(&app.cfg);
                }
                Event::Tray(TrayCmd::Mode(m)) => {
                    if m == Mode::Drive
                        && app.cfg.mode != Mode::Drive
                        && !ui::yes_no(
                            "OpenDive",
                            "Drive mode clicks and types for you. Risky steps still ask first. Switch to Drive?",
                        )
                    {
                        continue;
                    }
                    app.cfg.mode = m;
                    app.save();
                    app.ui.print(&format!("Mode: {}", m.name()));
                }
                Event::Tray(TrayCmd::ToggleLive) => app.toggle_live(),
                Event::Tray(TrayCmd::ToggleSpeak) => {
                    app.cfg.speak = !app.cfg.speak;
                    app.ui.speak.store(app.cfg.speak, Ordering::SeqCst);
                    app.save();
                }
                Event::Tray(TrayCmd::TogglePrivate) => {
                    app.cfg.private_mode = !app.cfg.private_mode;
                    app.save();
                    app.ui.print(if app.cfg.private_mode {
                        "Private mode: only the front window is captured."
                    } else {
                        "Private mode off."
                    });
                }
                Event::Tray(TrayCmd::SetKey) => app.set_key(),
                Event::KeySaved(v) => app.key_saved(&v),
                Event::ConfigSaved => {
                    let old_mode = app.cfg.mode;
                    app.cfg = Config::load();
                    warm(&app.cfg);
                    app.ui.speak.store(app.cfg.speak, Ordering::SeqCst);
                    ui::set_notch_provider(&app.cfg.provider);
                    app.menu();
                    if app.cfg.mode != old_mode {
                        app.ui.print(&format!("Mode: {}", app.cfg.mode.name()));
                    }
                }
                Event::Tray(TrayCmd::OpenSettings) => {
                    app.open_settings_window(SettingsTab::General);
                }
                Event::Tray(TrayCmd::OpenLogs) => {
                    let d = data_dir().join("runs");
                    let _ = std::fs::create_dir_all(&d);
                    shell::open_path(&d.to_string_lossy());
                }
                Event::Tray(TrayCmd::Quit) => {
                    app.signals.request_stop();
                    if let Some((m, s)) = app.live.take() {
                        s.request_stop();
                        m.stop();
                    }
                    ui::quit_ui();
                    break;
                }
            }
        }
    });
    ui::run_ui(tray_tx);
    0
}
