//! The Linux desktop app: hotkey, overlay, microphone, voice, live mode.
//!
//! The same shape as the Windows tray app without the tray: one controller
//! thread owns the state, each task runs on its own worker so Esc twice can
//! always stop it, and the notch at the top of the screen shows what is
//! happening. Settings are changed from the terminal (`opendive mode`,
//! `opendive provider`, `opendive key set`) or by editing the config file;
//! the running app notices the file change and picks it up.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use super::audio::{Mic, on_path};
use super::computer::LinuxComputer;
use super::hotkey::{self, AGENT_ACTIVE, HookEvent};
use super::overlay;
use super::tts::Voice;
use crate::audio::{RATE, get_stt};
use crate::brain::{Agent, RunResult, Signals, Ui};
use crate::config::{Config, Mode, data_dir, key_vendor, needs_key, redact, split_spec};
use crate::decide::get_decider;
use crate::live::run_live;
use crate::providers::{get_provider, warm};
use crate::theme;

enum Event {
    Hook(HookEvent),
    Request(String),
    Done(RunResult),
    LiveEnded,
    Quit,
}

/// How settings are changed without a tray, shown on first run and by `opendive help`.
pub fn settings_help() -> String {
    format!(
        "Settings (no tray on Linux yet):\n\
         \x20 opendive key set openai        save an API key (keyring, or an owner-only file)\n\
         \x20 opendive mode drive            let it click and type (dry-run shows only)\n\
         \x20 opendive provider openai:gpt-5-mini\n\
         \x20 opendive config                print the settings file\n\
         \x20 settings file: {}\n\
         The running app picks up changes to that file.",
        Config::path().display()
    )
}

/// The missing-key message with the Linux way to fix it.
pub fn missing_key(cfg: &Config) -> Option<String> {
    cfg.missing_key()?;
    let v = split_spec(&cfg.provider).0;
    let k = key_vendor(&v);
    Some(format!(
        "No API key for {v}. In a terminal: opendive key set {k}"
    ))
}

const DRY_RUN_NOTE: &str = "Dry run: OpenDive shows what it would do but won't click or type. Run `opendive mode drive` to let it act.";

/// When the current run started, and whether its first real action was timed.
struct RunClock {
    started: Option<Instant>,
    noted: bool,
}

/// Status on the notch and the terminal, replies spoken, confirmations in a
/// zenity or kdialog Yes/No box.
pub struct AppUi {
    voice: Voice,
    speak: AtomicBool,
    log: Mutex<Option<std::fs::File>>,
    clock: Mutex<RunClock>,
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
            log: Mutex::new(log),
            clock: Mutex::new(RunClock {
                started: None,
                noted: false,
            }),
        }
    }

    fn begin_run(&self) {
        if let Ok(mut c) = self.clock.lock() {
            c.started = Some(Instant::now());
            c.noted = false;
        }
        overlay::set_first_action(None);
    }

    fn note_first_action(&self, line: &str) {
        if !theme::is_action_line(line) {
            return;
        }
        let ms = {
            let Ok(mut c) = self.clock.lock() else {
                return;
            };
            let Some(t0) = c.started.filter(|_| !c.noted) else {
                return;
            };
            c.noted = true;
            t0.elapsed().as_millis()
        };
        overlay::set_first_action(Some(&theme::first_action_label(ms)));
    }

    fn write_log(&self, line: &str) {
        let safe = redact(line);
        println!("{safe}");
        if let Ok(mut g) = self.log.lock()
            && let Some(f) = g.as_mut()
        {
            use std::io::Write;
            let _ = writeln!(f, "{safe}");
        }
    }
}

impl Ui for AppUi {
    fn print(&self, line: &str) {
        self.note_first_action(line);
        overlay::overlay_status(line);
        self.write_log(line);
    }
    fn say(&self, text: &str) {
        overlay::overlay_status(text);
        self.write_log(&format!("say: {text}"));
        if self.speak.load(Ordering::SeqCst) {
            self.voice.say(text);
        }
    }
    fn confirm(&self, what: &str, reason: &str) -> bool {
        match confirm_box(what, reason) {
            Some(yes) => yes,
            None => {
                self.print("Skipped a risky step: install zenity or kdialog so OpenDive can ask you first.");
                false
            }
        }
    }
}

/// Text for zenity, which reads Pango markup unless told otherwise.
fn plain(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .collect()
}

/// Ask Yes/No with zenity or kdialog. Defaults to No; None when neither is installed.
fn confirm_box(what: &str, reason: &str) -> Option<bool> {
    let text = plain(&format!(
        "OpenDive wants to:\n\n{what}\n\nWhy it asks: {reason}\n\nRun it?"
    ));
    let status = if on_path("zenity") {
        std::process::Command::new("zenity")
            .args([
                "--question",
                "--no-markup",
                "--default-cancel",
                "--timeout=120",
                "--title=OpenDive: confirm",
                "--ok-label=Run it",
                "--cancel-label=No",
                "--text",
                &text,
            ])
            .status()
    } else if on_path("kdialog") {
        std::process::Command::new("kdialog")
            .args(["--title", "OpenDive: confirm", "--warningyesno", &text])
            .status()
    } else {
        return None;
    };
    Some(status.map(|s| s.success()).unwrap_or(false))
}

type Shared = Arc<Mutex<Option<LinuxComputer>>>;

/// Run `f` with the shared computer, set up for this task, and give its
/// screenshot memory back afterwards.
fn with_computer<R>(shared: &Shared, cfg: &Config, f: impl FnOnce(&mut LinuxComputer) -> R) -> R {
    let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
    let c = match guard.as_mut() {
        Some(c) => {
            c.begin(cfg.private_mode, cfg.elements, cfg.change_threshold);
            c
        }
        None => guard.insert(LinuxComputer::new(
            cfg.private_mode,
            cfg.elements,
            cfg.change_threshold,
        )),
    };
    let r = f(c);
    c.idle();
    r
}

fn config_mtime() -> Option<SystemTime> {
    std::fs::metadata(Config::path())
        .and_then(|m| m.modified())
        .ok()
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
    computer: Shared,
    mtime: Option<SystemTime>,
}

impl App {
    fn save(&mut self) {
        if let Err(e) = self.cfg.save() {
            self.ui.print(&format!("Could not save settings: {e}"));
        }
        self.mtime = config_mtime();
        overlay::set_provider(&self.cfg.provider);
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
        if let Some(e) = missing_key(&self.cfg) {
            self.ui.print(&e);
            return;
        }
        if self.cfg.mode == Mode::DryRun {
            self.ui.print(DRY_RUN_NOTE);
        }
        self.busy = true;
        self.ui.begin_run();
        overlay::overlay_working(true);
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
            // Talking over a running task stops it.
            self.signals.request_stop();
        }
        self.ui.voice.hush();
        // Open the model and speech-to-text connections while the person talks.
        warm(&self.cfg);
        match Mic::start() {
            Ok((m, rx)) => {
                self.mic = Some(m);
                self.mic_rx = Some(rx);
                overlay::overlay_listening(true);
            }
            Err(e) => self.ui.print(&e),
        }
    }

    fn talk_up(&mut self) {
        let (Some(m), Some(rx)) = (self.mic.take(), self.mic_rx.take()) else {
            return;
        };
        m.stop();
        overlay::overlay_listening(false);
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
            overlay::overlay_listening(false);
            self.ui.print("Live mode off.");
            return;
        }
        if self.busy {
            self.ui.print("Finish or stop the current request first.");
            return;
        }
        if let Some(e) = missing_key(&self.cfg) {
            return self.ui.print(&e);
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
        overlay::overlay_listening(true);
        self.live = Some((mic, sig));
    }

    /// The settings file changed (an edit, `opendive mode`, `key set` moving
    /// the provider): reload it like the Windows settings window does.
    fn reload_if_changed(&mut self) {
        let now = config_mtime();
        if now == self.mtime {
            return;
        }
        self.mtime = now;
        let old_mode = self.cfg.mode;
        let old_provider = self.cfg.provider.clone();
        let (cfg, err) = Config::load_checked();
        if let Some(e) = err {
            self.ui.print(&e);
            return;
        }
        self.cfg = cfg;
        let notes = self.cfg.auto_pick();
        self.ui.speak.store(self.cfg.speak, Ordering::SeqCst);
        overlay::set_provider(&self.cfg.provider);
        warm(&self.cfg);
        if !notes.is_empty() {
            self.ui.print(&notes.join(" "));
        } else if self.cfg.mode != old_mode {
            self.ui.print(&format!("Mode: {}", self.cfg.mode.name()));
        } else if self.cfg.provider != old_provider {
            self.ui.print(&format!("Model: {}", self.cfg.provider));
        }
    }

    /// The first run: say where things are, once.
    fn onboard(&mut self) {
        if self.cfg.onboarded {
            return;
        }
        println!(
            "\nWelcome to OpenDive.\n\
             The notch at the top of the screen shows what it is doing.\n\
             Hold Ctrl+Space and talk. Esc twice stops a task.\n\
             It starts in Dry run: it shows what it would do and never clicks or types.\n\
             Screenshots of your screen and your request go to the model service you choose.\n\n{}\n",
            settings_help()
        );
        self.cfg.onboarded = true;
        self.save();
    }

    fn stop(&mut self) {
        self.signals.request_stop();
        self.ui.voice.hush();
        overlay::overlay_clear();
        if self.busy {
            self.ui.print("Stopping…");
        }
    }

    fn shutdown(&mut self) {
        self.signals.request_stop();
        if let Some(m) = self.mic.take() {
            m.stop();
        }
        if let Some((m, s)) = self.live.take() {
            s.request_stop();
            m.stop();
        }
        self.ui.voice.hush();
    }
}

/// Options for [`run_with`].
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Start in live mode (always listening).
    pub live: bool,
    /// Quit after this long (for tests).
    pub exit_after: Option<Duration>,
}

/// Run the app until killed. Returns the process exit code.
pub fn run(cfg: Config) -> i32 {
    run_with(cfg, Options::default())
}

pub fn run_with(mut cfg: Config, opts: Options) -> i32 {
    if std::env::var_os("DISPLAY").is_none_or(|d| d.is_empty()) {
        eprintln!(
            "OpenDive needs an X11 display (DISPLAY is not set). Under Wayland, run it in an X11 session or XWayland; `opendive run --fake` works anywhere."
        );
        return 1;
    }
    let picked = cfg.auto_pick();
    if !picked.is_empty() {
        let _ = cfg.save();
    }
    let (tx, rx) = channel::<Event>();
    let signals = Signals::default();

    if let Err(e) = overlay::start() {
        eprintln!("opendive: no on-screen notch ({e}); status goes to this terminal only");
    }
    overlay::set_provider(&cfg.provider);

    let (hook_tx, hook_rx) = channel::<HookEvent>();
    let fwd = tx.clone();
    std::thread::spawn(move || {
        for h in hook_rx {
            if fwd.send(Event::Hook(h)).is_err() {
                break;
            }
        }
    });
    let hook = hotkey::start(signals.clone(), hook_tx);

    if let Some(after) = opts.exit_after {
        let quit = tx.clone();
        std::thread::spawn(move || {
            std::thread::sleep(after);
            let _ = quit.send(Event::Quit);
        });
    }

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
        mtime: config_mtime(),
    };
    // Connections get ready while the person reads the notch.
    warm(&app.cfg);
    {
        let shared = app.computer.clone();
        let cfg = app.cfg.clone();
        std::thread::spawn(move || {
            let c = LinuxComputer::new(cfg.private_mode, cfg.elements, cfg.change_threshold);
            c.warm();
            let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
            if g.is_none() {
                *g = Some(c);
            }
        });
    }
    app.onboard();
    if !picked.is_empty() {
        app.ui.print(&picked.join(" "));
    }
    app.ui.print(&match (missing_key(&app.cfg), app.cfg.mode) {
        (Some(e), _) => e,
        (None, Mode::DryRun) => {
            "OpenDive is ready in Dry run: it shows but won't click. Ctrl+Space to talk; `opendive mode drive` lets it act.".to_string()
        }
        _ => "OpenDive is ready. Ctrl+Space to talk.".to_string(),
    });
    if let Err(e) = &hook {
        app.ui.print(&format!(
            "No global keys ({e}): Ctrl+Space and Esc twice won't work, and I won't act."
        ));
    }
    if needs_key(&split_spec(&app.cfg.stt).0)
        && app.cfg.api_key(&split_spec(&app.cfg.stt).0).is_none()
    {
        println!("Note: speech to text ({}) has no key yet.", app.cfg.stt);
    }
    if opts.live {
        app.toggle_live();
    }
    loop {
        let ev = match rx.recv_timeout(Duration::from_millis(1500)) {
            Ok(ev) => ev,
            Err(RecvTimeoutError::Timeout) => {
                app.reload_if_changed();
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match ev {
            Event::Request(t) => {
                app.ui.print(&format!("“{t}”"));
                app.request(t);
            }
            Event::Done(r) => {
                app.busy = false;
                overlay::overlay_working(false);
                let line = if r.summary.is_empty() {
                    r.status.clone()
                } else {
                    r.summary.clone()
                };
                app.ui.print(&line);
                overlay::overlay_clear();
            }
            Event::LiveEnded => {
                if let Some((m, _)) = app.live.take() {
                    m.stop();
                    overlay::overlay_listening(false);
                }
            }
            Event::Hook(HookEvent::TalkDown) => app.talk_down(),
            Event::Hook(HookEvent::TalkUp) => app.talk_up(),
            Event::Hook(HookEvent::Stop) => {
                if app.live.is_some() {
                    app.toggle_live();
                } else {
                    app.stop();
                }
            }
            Event::Quit => break,
        }
    }
    app.shutdown();
    overlay::quit();
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_key_points_to_the_terminal_command() {
        let cfg = Config {
            provider: "anthropic:claude-x".into(),
            ..Config::default()
        };
        // Only meaningful when no key is around in the environment or keyring.
        if cfg.missing_key().is_some() {
            let m = missing_key(&cfg).unwrap();
            assert!(m.contains("opendive key set anthropic"), "{m}");
            assert!(!m.contains("tray"));
        }
        let fake = Config {
            provider: "fake:demo".into(),
            ..Config::default()
        };
        assert_eq!(missing_key(&fake), None);
    }

    #[test]
    fn settings_help_names_the_commands_and_file() {
        let h = settings_help();
        assert!(h.contains("opendive key set"));
        assert!(h.contains("opendive mode drive"));
        assert!(h.contains("config.json"));
    }

    /// The whole app on a real X server: hold Ctrl+Space, a stand-in
    /// recorder and the fake speech to text make a request, the demo model
    /// plans it in dry run. Needs a private home and a stand-in `arecord`:
    /// `OPENDIVE_HOME=$(mktemp -d) OPENDIVE_KEYRING=file OPENDIVE_RECORDER=arecord
    /// PATH=<dir with a fake arecord>:$PATH xvfb-run -a cargo test -- --ignored live_x_push`.
    #[test]
    #[ignore]
    fn live_x_push_to_talk_runs_a_request() {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{ConnectionExt as _, KEY_PRESS_EVENT, KEY_RELEASE_EVENT};
        use x11rb::protocol::xtest::ConnectionExt as _;
        let home = std::env::var("OPENDIVE_HOME").expect("set OPENDIVE_HOME to a temp dir");
        let cfg = Config {
            provider: "fake:demo".into(),
            stt: "fake:open notepad and type hello".into(),
            onboarded: true,
            speak: false,
            ..Config::default()
        };
        let app = std::thread::spawn(move || {
            run_with(
                cfg,
                Options {
                    live: false,
                    exit_after: Some(Duration::from_secs(8)),
                },
            )
        });
        std::thread::sleep(Duration::from_secs(2));
        let (c, n) = x11rb::connect(None).unwrap();
        let root = c.setup().roots[n].root;
        let (min, max) = (c.setup().min_keycode, c.setup().max_keycode);
        let map = c
            .get_keyboard_mapping(min, max - min + 1)
            .unwrap()
            .reply()
            .unwrap();
        let per = map.keysyms_per_keycode as usize;
        let code = |sym: u32| {
            map.keysyms
                .chunks(per)
                .position(|k| k.first() == Some(&sym))
                .map(|i| min + i as u8)
                .unwrap()
        };
        let (ctrl, space) = (code(0xffe3), code(0x20));
        let send = |kind: u8, k: u8, wait: u64| {
            c.xtest_fake_input(kind, k, x11rb::CURRENT_TIME, root, 0, 0, 0)
                .unwrap();
            c.flush().unwrap();
            std::thread::sleep(Duration::from_millis(wait));
        };
        send(KEY_PRESS_EVENT, ctrl, 30);
        send(KEY_PRESS_EVENT, space, 800);
        send(KEY_RELEASE_EVENT, space, 30);
        send(KEY_RELEASE_EVENT, ctrl, 30);
        assert_eq!(app.join().unwrap(), 0);
        let log =
            std::fs::read_to_string(std::path::Path::new(&home).join("opendive.log")).unwrap();
        assert!(log.contains("“open notepad and type hello”"), "{log}");
        assert!(log.contains("Dry run"), "{log}");
    }

    #[test]
    fn confirm_text_has_no_control_characters() {
        assert_eq!(plain("a\u{1b}[31mb\nc\t"), "a[31mb\nc");
    }
}
