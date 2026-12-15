//! `freefall` with no arguments starts the tray app. Subcommands are for
//! the terminal, scripts and other agents; see `freefall help`.
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::io::Read;
#[cfg(windows)]
use std::io::BufRead;
use std::sync::Arc;

use freefall::brain::{Agent, Signals, TerminalUi, Ui};
use freefall::computer::{Computer, FakeComputer};
use freefall::config::{Config, Mode, data_dir, split_spec};
use freefall::decide::get_decider;
use freefall::mcp::{MakeComputer, Server, StderrUi};
use freefall::providers::get_provider;

const HELP: &str = "Freefall for Windows: talk, it clicks.

  freefall                       start the tray app (Ctrl+Space to talk, Esc twice to stop)
  freefall run \"task\"            run one task from the terminal
      --mode dry-run|drive|guide|background   (default: your setting, dry run at first)
      --provider vendor:model    e.g. openai:gpt-5-mini, anthropic:claude-…, ollama:qwen2.5vl
      --fake                     use a blank fake screen (nothing on your screen is touched)
      --yes                      answer risky-step confirmations in the terminal
  freefall demo                  a dry run with the built-in demo model, no key needed
  freefall live                  always-listening mode in the terminal (Esc twice to stop)
  freefall mcp                   MCP server on stdio for other agents
  freefall key set VENDOR        read a key from stdin into Windows Credential Manager
  freefall key delete VENDOR
  freefall doctor                show settings, keys found, screens and data folder
  freefall bench [N] [--model]   time capture and encode (and the model's first token)
  freefall replay FILE.jsonl     read back a saved run and re-check it against today's rules
  freefall config                print the settings file path and contents
";

fn attach_console() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AllocConsole, AttachConsole};
        if AttachConsole(ATTACH_PARENT_PROCESS).is_err() {
            let _ = AllocConsole();
        }
    }
}

fn make_computer(cfg: &Config, fake: bool) -> Box<dyn Computer> {
    #[cfg(windows)]
    if !fake {
        freefall::win::dpi_aware();
        return Box::new(freefall::win::computer::WinComputer::new(cfg.private_mode, cfg.elements, cfg.change_threshold));
    }
    let _ = (cfg, fake);
    Box::new(FakeComputer::default())
}

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn opt(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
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
        eprintln!("say what to do: freefall run \"open notepad and type hello\"");
        return 2;
    }
    let fake = flag(args, "--fake") || !cfg!(windows);
    let provider = match get_provider(&cfg.provider, &cfg) {
        Ok(p) => Arc::from(p),
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let decider = get_decider(&cfg.decider, &cfg).ok();
    let ui: Arc<dyn Ui> = Arc::new(TerminalUi { ask: flag(args, "--yes") || cfg.confirmations });
    let signals = Signals::default();
    #[cfg(windows)]
    if !fake {
        let (tx, _rx) = std::sync::mpsc::channel();
        freefall::win::hook::start(signals.clone(), tx);
        freefall::win::hook::AGENT_ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
        std::mem::forget(_rx);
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
    let r = Agent::new(cfg, provider, None, &mut computer, Arc::new(TerminalUi { ask: false }), Signals::default()).run("open notepad and type hello");
    println!("\n{}: {}", r.status, r.summary);
    0
}

fn doctor(cfg: &Config) -> i32 {
    println!("Settings: {}", Config::path().display());
    println!("Data folder: {}", data_dir().display());
    println!("Mode: {}  Provider: {}  Speech to text: {}  Risk check: {}", cfg.mode.name(), cfg.provider, cfg.stt, cfg.decider);
    let mut vendors: Vec<String> = ["openai", "anthropic", "gemini", "openrouter"].iter().map(|s| s.to_string()).collect();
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
    for m in freefall::win::capture::monitors() {
        println!("  screen {}: {}x{} at ({}, {}){}", m.index, m.rect[2], m.rect[3], m.rect[0], m.rect[1], if m.primary { " (main)" } else { "" });
    }
    match get_provider(&cfg.provider, cfg) {
        Ok(p) => println!("Provider ready: {}", p.name()),
        Err(e) => println!("Provider problem: {e}"),
    }
    0
}

fn key(args: &[String]) -> i32 {
    let (Some(op), Some(vendor)) = (args.first(), args.get(1)) else {
        eprintln!("freefall key set VENDOR   (then paste the key and press Enter)");
        return 2;
    };
    let vendor = freefall::config::key_vendor(&vendor.to_lowercase()).to_string();
    #[cfg(windows)]
    {
        use freefall::win::creds;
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
                    Ok(()) => println!("Saved in Windows Credential Manager as Freefall/{vendor}."),
                    Err(e) => {
                        eprintln!("{e}");
                        return 1;
                    }
                }
            }
            "delete" => println!("{}", if creds::delete(&vendor) { "Deleted." } else { "No key was stored." }),
            _ => {
                eprintln!("use set or delete");
                return 2;
            }
        }
        0
    }
    #[cfg(not(windows))]
    {
        let _ = op;
        eprintln!("Credential Manager is Windows only; set the {vendor} key in an environment variable instead.");
        1
    }
}

fn mcp(cfg: Config) -> i32 {
    let make: MakeComputer = Arc::new(|c: &Config| make_computer(c, !cfg!(windows)));
    let mut server = Server::new(cfg, make, Arc::new(StderrUi));
    let stdin = std::io::stdin();
    server.serve(stdin.lock(), std::io::stdout());
    0
}

fn bench(cfg: Config, args: &[String]) -> i32 {
    let n = positional(args).first().and_then(|s| s.parse().ok()).unwrap_or(10);
    let fake = flag(args, "--fake") || !cfg!(windows);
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
    match freefall::bench::run(&cfg, computer.as_mut(), n, provider.as_deref()) {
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
        eprintln!("freefall replay FILE.jsonl   (runs are saved in {})", data_dir().join("runs").display());
        return 2;
    };
    let mut s = String::new();
    if let Err(e) = std::fs::File::open(path).and_then(|mut f| f.read_to_string(&mut s)) {
        eprintln!("{path}: {e}");
        return 1;
    }
    let r = freefall::replay::replay(&s);
    for l in &r.lines {
        println!("{l}");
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
        use freefall::audio::get_stt;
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
        let (mic, rx) = match freefall::win::audio::Mic::start() {
            Ok(x) => x,
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        };
        let quit = Signals::default();
        let (tx, hook_rx) = std::sync::mpsc::channel();
        freefall::win::hook::start(quit.clone(), tx);
        let stopper = quit.clone();
        std::thread::spawn(move || {
            for ev in hook_rx {
                if ev == freefall::win::hook::HookEvent::Stop {
                    stopper.request_stop();
                    break;
                }
            }
            mic.stop();
        });
        let decider = get_decider(&cfg.decider, &cfg).ok();
        let mut computer = make_computer(&cfg, false);
        let ui: Arc<dyn Ui> = Arc::new(TerminalUi { ask: cfg.confirmations });
        freefall::live::run_live(cfg, rx, stt, provider, decider, computer.as_mut(), ui, quit);
        0
    }
    #[cfg(not(windows))]
    {
        let _ = cfg;
        eprintln!("Live mode needs the Windows microphone.");
        1
    }
}

fn main() {
    #[cfg(windows)]
    freefall::config::set_key_store(Box::new(freefall::win::creds::read));
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cfg = Config::load();
    let Some(cmd) = args.first().cloned() else {
        #[cfg(windows)]
        std::process::exit(freefall::win::app::run(cfg));
        #[cfg(not(windows))]
        {
            println!("{HELP}");
            return;
        }
    };
    attach_console();
    let rest = &args[1..];
    let code = match cmd.as_str() {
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
            println!("{}\n{}", Config::path().display(), serde_json::to_string_pretty(&cfg).unwrap_or_default());
            0
        }
        "help" | "--help" | "-h" => {
            println!("{HELP}");
            0
        }
        "--version" | "version" => {
            println!("freefall {}", env!("CARGO_PKG_VERSION"));
            0
        }
        other => {
            eprintln!("unknown command {other:?}\n\n{HELP}");
            2
        }
    };
    std::process::exit(code);
}
