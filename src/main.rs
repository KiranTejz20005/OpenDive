//! `opendive` with no arguments starts the tray app. Subcommands are for
//! the terminal, scripts and other agents; see `opendive help`.

#[cfg(any(windows, target_os = "linux"))]
use std::io::BufRead;
use std::io::Read;
use std::sync::Arc;

use opendive::brain::{Agent, Signals, TerminalUi, Ui};
use opendive::computer::{Computer, FakeComputer};
use opendive::config::{Config, Mode, data_dir, split_spec};
use opendive::decide::get_decider;
use opendive::mcp::{MakeComputer, Server, StderrUi};
use opendive::providers::get_provider;

#[cfg(not(target_os = "linux"))]
const HELP: &str = "OpenDive for Windows: talk, it clicks.

  opendive                       start the tray app (Ctrl+Space to talk, Esc twice to stop)
  opendive run \"task\"            run one task from the terminal
      --mode dry-run|drive|guide|background   (default: your setting, dry run at first)
      --provider vendor:model    e.g. openai:gpt-5-mini, anthropic:claude-…, ollama:qwen2.5vl
      --fake                     use a blank fake screen (nothing on your screen is touched)
      --yes                      answer risky-step confirmations in the terminal
  opendive demo                  a dry run with the built-in demo model, no key needed
  opendive live                  always-listening mode in the terminal (Esc twice to stop)
  opendive mcp                   MCP server on stdio for other agents
  opendive key set VENDOR        read a key from stdin into Windows Credential Manager
  opendive key delete VENDOR
  opendive doctor                show settings, keys found, screens and data folder
  opendive bench [N] [--model]   time capture and encode (and the model's first token)
  opendive replay FILE.jsonl     read back a saved run and re-check it against today's rules
  opendive config                print the settings file path and contents
";

#[cfg(target_os = "linux")]
const HELP: &str = "OpenDive for Linux (X11): talk, it clicks.

  opendive                       start the app: a notch at the top of the screen,
                                 hold Ctrl+Space to talk, Esc twice to stop
  opendive app --live            start the app always listening
  opendive run \"task\"            run one task from the terminal
      --mode dry-run|drive|guide|background   (default: your setting, dry run at first)
      --provider vendor:model    e.g. openai:gpt-5-mini, anthropic:claude-…, ollama:qwen2.5vl
      --fake                     use a blank fake screen (nothing on your screen is touched)
      --yes                      answer risky-step confirmations in the terminal
  opendive demo                  a dry run with the built-in demo model, no key needed
  opendive live                  always-listening mode in the terminal (Esc twice to stop)
  opendive mcp                   MCP server on stdio for other agents
  opendive key set VENDOR        read a key from stdin into the keyring (or an owner-only file)
  opendive key delete VENDOR
  opendive mode dry-run|drive|guide|background   change the saved mode
  opendive provider vendor:model change the saved planner model
  opendive doctor                show settings, keys found, screens, tools and data folder
  opendive bench [N] [--model]   time capture and encode (and the model's first token)
  opendive replay FILE.jsonl     read back a saved run and re-check it against today's rules
  opendive config                print the settings file path and contents

  Needs an X11 session (or XWayland). Microphone: pw-record, parec or arecord.
  Voice: spd-say or espeak-ng. Keyring: secret-tool. Confirmations: zenity or kdialog.
";

/// Whether this build drives the real screen (Windows, or Linux with X11).
const REAL_SCREEN: bool = cfg!(windows) || cfg!(target_os = "linux");

/// Linux needs an X display to drive the screen; say so instead of failing later.
#[cfg(target_os = "linux")]
fn need_display() -> Result<(), String> {
    if std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty()) {
        Ok(())
    } else {
        Err("No X11 display (DISPLAY is not set). Run in an X11 session or XWayland, or add --fake.".into())
    }
}

/// Start the global key listener for a terminal run, so Esc twice stops it.
#[cfg(target_os = "linux")]
fn linux_hotkeys(
    signals: Signals,
) -> std::sync::mpsc::Receiver<opendive::linux::hotkey::HookEvent> {
    let (tx, rx) = std::sync::mpsc::channel();
    if let Err(e) = opendive::linux::hotkey::start(signals, tx) {
        eprintln!(
            "warning: no global keys ({e}), so Esc twice can't stop this run and no input will be sent"
        );
    }
    opendive::linux::hotkey::AGENT_ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
    rx
}

/// opendive.exe is a console program, so `opendive run …` in a terminal
/// waits, prints and reads answers like any command. Started with no
/// arguments from Explorer, Windows gives it a console of its own: hide it,
/// since the tray app needs none. A console shared with a terminal is kept.
#[cfg(windows)]
fn drop_own_console() {
    use windows::Win32::System::Console::{FreeConsole, GetConsoleProcessList, GetConsoleWindow};
    use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};
    unsafe {
        let mut ids = [0u32; 4];
        if GetConsoleProcessList(&mut ids) <= 1 {
            let w = GetConsoleWindow();
            if !w.is_invalid() {
                let _ = ShowWindow(w, SW_HIDE);
            }
            let _ = FreeConsole();
        }
    }
}

fn make_computer(cfg: &Config, fake: bool) -> Box<dyn Computer> {
    #[cfg(windows)]
    if !fake {
        opendive::win::dpi_aware();
        return Box::new(opendive::win::computer::WinComputer::new(
            cfg.private_mode,
            cfg.elements,
            cfg.change_threshold,
        ));
    }
    #[cfg(target_os = "linux")]
    if !fake {
        return Box::new(opendive::linux::computer::LinuxComputer::new(
            cfg.private_mode,
            cfg.elements,
            cfg.change_threshold,
        ));
    }
    let _ = (cfg, fake);
    Box::new(FakeComputer::default())
}

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn opt(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn positional(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip = false;
    for a in args {
        if skip {
            skip = false;
            continue;
        }
        if a == "--mode" || a == "--provider" {
            skip = true;
            continue;
        }
        if a.starts_with("--") {
            continue;
        }
        out.push(a.clone());
    }
    out
}

fn apply(cfg: &mut Config, args: &[String]) -> Result<(), String> {
    if let Some(m) = opt(args, "--mode") {
        cfg.mode = Mode::parse(&m).ok_or_else(|| format!("unknown mode {m:?}"))?;
    }
    if let Some(p) = opt(args, "--provider") {
        cfg.provider = p;
    }
    Ok(())
}

fn run_task(mut cfg: Config, args: &[String]) -> i32 {
    if let Err(e) = apply(&mut cfg, args) {
        eprintln!("{e}");
        return 2;
    }
    let task = positional(args).join(" ");
    if task.trim().is_empty() {
        eprintln!("say what to do: opendive run \"open notepad and type hello\"");
        return 2;
    }
    let fake = flag(args, "--fake") || !REAL_SCREEN;
    #[cfg(target_os = "linux")]
    if !fake && let Err(e) = need_display() {
        eprintln!("{e}");
        return 1;
    }
    let provider = match get_provider(&cfg.provider, &cfg) {
        Ok(p) => Arc::from(p),
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let decider = get_decider(&cfg.decider, &cfg).ok();
    let ui: Arc<dyn Ui> = Arc::new(TerminalUi {
        ask: flag(args, "--yes") || cfg.confirmations,
    });
    let signals = Signals::default();
    #[cfg(windows)]
    if !fake {
        let (tx, _rx) = std::sync::mpsc::channel();
        if !opendive::win::hook::start(signals.clone(), tx) {
            eprintln!(
                "warning: Windows refused the keyboard hook, so Esc twice can't stop this run and no input will be sent"
            );
        }
        opendive::win::hook::AGENT_ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
        std::mem::forget(_rx);
    }
    #[cfg(target_os = "linux")]
    if !fake {
        std::mem::forget(linux_hotkeys(signals.clone()));
    }
    let mut computer = make_computer(&cfg, fake);
    let r = Agent::new(cfg, provider, decider, computer.as_mut(), ui, signals).run(&task);
    println!("\n{}: {}", r.status, r.summary);
    if let Some(e) = &r.error {
        eprintln!("error: {e}");
    }
    if r.status == "done" { 0 } else { 1 }
}

fn demo(mut cfg: Config) -> i32 {
    cfg.provider = "fake:demo".into();
    cfg.mode = Mode::DryRun;
    cfg.log_runs = false;
    println!("Demo: the built-in demo model plans a dry run on a blank fake screen.\n");
    let mut computer = FakeComputer::default();
    let provider = Arc::from(get_provider("fake:demo", &cfg).unwrap());
    let r = Agent::new(
        cfg,
        provider,
        None,
        &mut computer,
        Arc::new(TerminalUi { ask: false }),
        Signals::default(),
    )
    .run("open notepad and type hello");
    println!("\n{}: {}", r.status, r.summary);
    0
}

fn doctor(cfg: &Config) -> i32 {
    println!("Settings: {}", Config::path().display());
    println!("Data folder: {}", data_dir().display());
    println!(
        "Mode: {}  Provider: {}  Speech to text: {}  Risk check: {}",
        cfg.mode.name(),
        cfg.provider,
        cfg.stt,
        cfg.decider
    );
    let mut vendors: Vec<String> = ["openai", "anthropic", "gemini", "openrouter"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    for spec in [&cfg.provider, &cfg.stt, &cfg.decider] {
        let v = split_spec(spec).0;
        if !vendors.contains(&v) {
            vendors.push(v);
        }
    }
    for v in vendors {
        let found = cfg.api_key(&v).is_some();
        println!("  key for {v}: {}", if found { "found" } else { "not set" });
    }
    #[cfg(windows)]
    for m in opendive::win::capture::monitors() {
        println!(
            "  screen {}: {}x{} at ({}, {}){}",
            m.index,
            m.rect[2],
            m.rect[3],
            m.rect[0],
            m.rect[1],
            if m.primary { " (main)" } else { "" }
        );
    }
    #[cfg(target_os = "linux")]
    {
        use opendive::linux::audio::on_path;
        println!(
            "Display: {}  Session: {}",
            std::env::var("DISPLAY").unwrap_or_else(|_| "not set (X11 needed)".into()),
            std::env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "unknown".into())
        );
        for m in opendive::linux::capture::monitors() {
            println!(
                "  screen {}: {}x{} at ({}, {}){}",
                m.index,
                m.rect[2],
                m.rect[3],
                m.rect[0],
                m.rect[1],
                if m.primary { " (main)" } else { "" }
            );
        }
        let first = |tools: &[&str]| {
            tools
                .iter()
                .find(|t| on_path(t))
                .map(|t| t.to_string())
                .unwrap_or_else(|| "none".into())
        };
        println!(
            "  microphone: {}  voice: {}  confirmations: {}",
            first(opendive::linux::audio::RECORDERS),
            first(opendive::linux::tts::SPEAKERS),
            first(&["zenity", "kdialog"])
        );
        println!("  keys stored in {}", opendive::linux::creds::store_name());
    }
    match get_provider(&cfg.provider, cfg) {
        Ok(p) => {
            println!("Provider ready: {}", p.name());
            // The doctor command pings. Unit tests compile this file with
            // cfg(test) and must not open a socket.
            #[cfg(not(test))]
            if !model_ping(p.as_ref()) {
                println!(
                    "Fix: check the model ping above for {}. Verify the model name, the key and your access to it.",
                    p.name()
                );
            }
        }
        Err(e) => println!("Provider problem: {e}"),
    }
    0
}

/// One short reply from the configured text model. Failures are redacted.
/// True when the model answered with some text.
#[cfg(not(test))]
fn model_ping(p: &dyn opendive::providers::Provider) -> bool {
    use opendive::config::redact;
    use opendive::providers::Message;
    match p.complete(&[Message::user("Reply with the single word: ok")], &[], 20) {
        Ok(text) => {
            let reply = text.trim();
            if reply.is_empty() {
                println!("Model ping: FAIL no text returned within the 20-token ping limit");
                false
            } else {
                let shown: String = redact(reply).chars().take(20).collect();
                println!("Model ping: ok {shown}");
                true
            }
        }
        Err(e) => {
            println!("Model ping: FAIL {}", redact(&e));
            false
        }
    }
}

fn key(args: &[String]) -> i32 {
    let (Some(op), Some(vendor)) = (args.first(), args.get(1)) else {
        eprintln!("opendive key set VENDOR   (then paste the key and press Enter)");
        return 2;
    };
    let vendor = opendive::config::key_vendor(&vendor.to_lowercase()).to_string();
    #[cfg(windows)]
    {
        use opendive::win::creds;
        match op.as_str() {
            "set" => {
                eprintln!("Paste the {vendor} key and press Enter:");
                let mut s = String::new();
                let _ = std::io::stdin().lock().read_line(&mut s);
                if s.trim().is_empty() {
                    eprintln!("no key given");
                    return 2;
                }
                match creds::write(&vendor, s.trim()) {
                    Ok(()) => println!("Saved in Windows Credential Manager as OpenDive/{vendor}."),
                    Err(e) => {
                        eprintln!("{e}");
                        return 1;
                    }
                }
            }
            "delete" => println!(
                "{}",
                if creds::delete(&vendor) {
                    "Deleted."
                } else {
                    "No key was stored."
                }
            ),
            _ => {
                eprintln!("use set or delete");
                return 2;
            }
        }
        0
    }
    #[cfg(target_os = "linux")]
    {
        use opendive::linux::creds;
        match op.as_str() {
            "set" => {
                eprintln!("Paste the {vendor} key and press Enter:");
                let mut s = String::new();
                let _ = std::io::stdin().lock().read_line(&mut s);
                if s.trim().is_empty() {
                    eprintln!("no key given");
                    return 2;
                }
                match creds::write(&vendor, s.trim()) {
                    Ok(creds::Saved::Keyring) => {
                        println!("Saved in the keyring as OpenDive/{vendor}.")
                    }
                    Ok(creds::Saved::File(p)) => println!(
                        "No keyring answered, so it is saved in {} (readable by you only).",
                        p.display()
                    ),
                    Err(e) => {
                        eprintln!("{e}");
                        return 1;
                    }
                }
            }
            "delete" => println!(
                "{}",
                if creds::delete(&vendor) {
                    "Deleted."
                } else {
                    "No key was stored."
                }
            ),
            _ => {
                eprintln!("use set or delete");
                return 2;
            }
        }
        0
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = op;
        eprintln!(
            "Credential Manager is Windows only; set the {vendor} key in an environment variable instead."
        );
        1
    }
}

fn mcp(cfg: Config) -> i32 {
    #[cfg(target_os = "linux")]
    let headless = need_display().is_err();
    #[cfg(not(target_os = "linux"))]
    let headless = !REAL_SCREEN;
    let make: MakeComputer = Arc::new(move |c: &Config| make_computer(c, headless));
    let mut server = Server::new(cfg, make, Arc::new(StderrUi));
    #[cfg(windows)]
    if std::env::var("OPENDIVE_MCP_ALLOW_DRIVE").as_deref() == Ok("1") {
        // Driving: Esc twice must be able to stop a task.
        let (tx, rx) = std::sync::mpsc::channel();
        opendive::win::hook::start(server.signals(), tx);
        opendive::win::hook::AGENT_ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
        std::mem::forget(rx);
    }
    #[cfg(target_os = "linux")]
    if !headless && std::env::var("OPENDIVE_MCP_ALLOW_DRIVE").as_deref() == Ok("1") {
        std::mem::forget(linux_hotkeys(server.signals()));
    }
    let stdin = std::io::stdin();
    server.serve(stdin.lock(), std::io::stdout());
    0
}

fn bench(cfg: Config, args: &[String]) -> i32 {
    let n = positional(args)
        .first()
        .and_then(|s| s.parse().ok())
        .unwrap_or(10);
    let fake = flag(args, "--fake") || !REAL_SCREEN;
    #[cfg(target_os = "linux")]
    if !fake && let Err(e) = need_display() {
        eprintln!("{e}");
        return 1;
    }
    let mut computer = make_computer(&cfg, fake);
    let provider = if flag(args, "--model") {
        match get_provider(&cfg.provider, &cfg) {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        }
    } else {
        None
    };
    match opendive::bench::run(&cfg, computer.as_mut(), n, provider.as_deref()) {
        Ok(b) => {
            for l in b.report() {
                println!("{l}");
            }
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn replay(args: &[String]) -> i32 {
    let Some(path) = args.first() else {
        eprintln!(
            "opendive replay FILE.jsonl   (runs are saved in {})",
            data_dir().join("runs").display()
        );
        return 2;
    };
    let mut s = String::new();
    if let Err(e) = std::fs::File::open(path).and_then(|mut f| f.read_to_string(&mut s)) {
        eprintln!("{path}: {e}");
        return 1;
    }
    let r = opendive::replay::replay(&s);
    for l in &r.lines {
        println!("{l}");
    }
    if r.bad > 0 {
        println!("\n{} line(s) could not be read.", r.bad);
    }
    if r.changed.is_empty() {
        println!("\nToday's safety rules agree with this run.");
    } else {
        println!("\nToday's safety rules would now stop these:");
        for c in &r.changed {
            println!("  {c}");
        }
    }
    0
}

fn live(cfg: Config) -> i32 {
    #[cfg(windows)]
    {
        use opendive::audio::get_stt;
        let stt = match get_stt(&cfg.stt, &cfg) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        };
        let provider = match get_provider(&cfg.provider, &cfg) {
            Ok(p) => Arc::from(p),
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        };
        let (mic, rx) = match opendive::win::audio::Mic::start() {
            Ok(x) => x,
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        };
        let quit = Signals::default();
        let (tx, hook_rx) = std::sync::mpsc::channel();
        opendive::win::hook::start(quit.clone(), tx);
        let stopper = quit.clone();
        std::thread::spawn(move || {
            for ev in hook_rx {
                if ev == opendive::win::hook::HookEvent::Stop {
                    stopper.request_stop();
                    break;
                }
            }
            mic.stop();
        });
        let decider = get_decider(&cfg.decider, &cfg).ok();
        let mut computer = make_computer(&cfg, false);
        let ui: Arc<dyn Ui> = Arc::new(TerminalUi {
            ask: cfg.confirmations,
        });
        opendive::live::run_live(cfg, rx, stt, provider, decider, computer.as_mut(), ui, quit);
        0
    }
    #[cfg(target_os = "linux")]
    {
        use opendive::audio::get_stt;
        if let Err(e) = need_display() {
            eprintln!("{e}");
            return 1;
        }
        let stt = match get_stt(&cfg.stt, &cfg) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        };
        let provider = match get_provider(&cfg.provider, &cfg) {
            Ok(p) => Arc::from(p),
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        };
        let (mic, rx) = match opendive::linux::audio::Mic::start() {
            Ok(x) => x,
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        };
        let quit = Signals::default();
        let (tx, hook_rx) = std::sync::mpsc::channel();
        if let Err(e) = opendive::linux::hotkey::start(quit.clone(), tx) {
            eprintln!("warning: no global keys ({e}); say \"stop\" or press Ctrl+C to end");
        }
        let stopper = quit.clone();
        std::thread::spawn(move || {
            for ev in hook_rx {
                if ev == opendive::linux::hotkey::HookEvent::Stop {
                    stopper.request_stop();
                    break;
                }
            }
            mic.stop();
        });
        let decider = get_decider(&cfg.decider, &cfg).ok();
        let mut computer = make_computer(&cfg, false);
        let ui: Arc<dyn Ui> = Arc::new(TerminalUi {
            ask: cfg.confirmations,
        });
        opendive::live::run_live(cfg, rx, stt, provider, decider, computer.as_mut(), ui, quit);
        0
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = cfg;
        eprintln!("Live mode needs the Windows microphone.");
        1
    }
}

/// `opendive mode drive` and `opendive provider vendor:model`: change one
/// saved setting from the terminal (Linux has no tray yet).
#[cfg(target_os = "linux")]
fn set_setting(mut cfg: Config, what: &str, args: &[String]) -> i32 {
    let Some(value) = args.first() else {
        match what {
            "mode" => println!("{}", cfg.mode.name()),
            _ => println!("{}", cfg.provider),
        }
        return 0;
    };
    match what {
        "mode" => match Mode::parse(value) {
            Some(m) => cfg.mode = m,
            None => {
                eprintln!("unknown mode {value:?}: use dry-run, drive, guide or background");
                return 2;
            }
        },
        _ => {
            if let Err(e) = get_provider(value, &cfg) {
                eprintln!("{e}");
                return 1;
            }
            cfg.provider = value.clone();
        }
    }
    match cfg.save() {
        Ok(()) => {
            println!("Saved. A running OpenDive picks it up in a moment.");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn main() {
    #[cfg(windows)]
    opendive::config::set_key_store(Box::new(opendive::win::creds::read));
    #[cfg(target_os = "linux")]
    opendive::config::set_key_store(Box::new(opendive::linux::creds::read));
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cfg = Config::load();
    let Some(cmd) = args.first().cloned() else {
        #[cfg(windows)]
        {
            drop_own_console();
            std::process::exit(opendive::win::app::run(cfg));
        }
        #[cfg(target_os = "linux")]
        {
            std::process::exit(opendive::linux::app::run(cfg));
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            println!("{HELP}");
            return;
        }
    };
    let rest = &args[1..];
    let code = match cmd.as_str() {
        #[cfg(target_os = "linux")]
        "app" | "--exit-after" => {
            // `--exit-after SECS` (hidden) quits by itself, for tests.
            let exit_after = if cmd == "--exit-after" {
                rest.first().cloned()
            } else {
                opt(rest, "--exit-after")
            }
            .and_then(|s| s.parse::<f64>().ok())
            .map(std::time::Duration::from_secs_f64);
            opendive::linux::app::run_with(
                cfg,
                opendive::linux::app::Options {
                    live: flag(rest, "--live"),
                    exit_after,
                },
            )
        }
        #[cfg(target_os = "linux")]
        "mode" | "provider" => set_setting(cfg, &cmd, rest),
        "run" => run_task(cfg, rest),
        "demo" => demo(cfg),
        "doctor" => doctor(&cfg),
        "key" => key(rest),
        "mcp" => mcp(cfg),
        "live" => live(cfg),
        "bench" => bench(cfg, rest),
        "replay" => replay(rest),
        "config" => {
            if !Config::path().exists() {
                let _ = cfg.save();
            }
            println!(
                "{}\n{}",
                Config::path().display(),
                serde_json::to_string_pretty(&cfg).unwrap_or_default()
            );
            0
        }
        "help" | "--help" | "-h" => {
            println!("{HELP}");
            0
        }
        "--version" | "version" => {
            println!("opendive {}", env!("CARGO_PKG_VERSION"));
            0
        }
        other => {
            eprintln!("unknown command {other:?}\n\n{HELP}");
            2
        }
    };
    std::process::exit(code);
}
