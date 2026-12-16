//! Settings, API keys and base URLs.
//!
//! Settings live in `%APPDATA%\OpenDive\config.json`. API keys never go in
//! that file: they come from environment variables or, on Windows, from
//! Windows Credential Manager (`OpenDive/<vendor>` generic credentials).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Plan every step and show where it would act; post nothing.
    #[default]
    DryRun,
    /// Act through UI Automation and keys only; the pointer stays put.
    Background,
    /// Act with the system mouse and keyboard.
    Drive,
    /// Explain, point and draw; never act.
    Guide,
}

impl Mode {
    pub fn parse(s: &str) -> Option<Mode> {
        match s.to_lowercase().replace('_', "-").as_str() {
            "dry-run" | "dryrun" | "dry" => Some(Mode::DryRun),
            "background" | "bg" => Some(Mode::Background),
            "drive" | "live" => Some(Mode::Drive),
            "guide" => Some(Mode::Guide),
            _ => None,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Mode::DryRun => "dry-run",
            Mode::Background => "background",
            Mode::Drive => "drive",
            Mode::Guide => "guide",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Planner, as `vendor:model`.
    pub provider: String,
    /// Risk and step-done judgments: `local` (offline heuristic) or a provider spec.
    pub decider: String,
    /// Speech to text, as `vendor:model` (an OpenAI-compatible transcription endpoint).
    pub stt: String,
    pub mode: Mode,
    /// Ask before irreversible, high-risk steps (send, delete, pay, credentials).
    pub confirmations: bool,
    /// Speak replies with the Windows voice (offline).
    pub speak: bool,
    /// Private mode: capture only the window that was in front when the task
    /// started, and stop if another app takes its place.
    pub private_mode: bool,

    pub max_edge: usize,
    pub fps: f64,
    pub jpeg_quality: u8,
    pub change_threshold: f64,
    pub heartbeat_s: f64,

    /// 0 means the mode default from [`Self::turn_limit`] (10 in Drive, 6
    /// otherwise). Any other value is the turn limit in every mode.
    /// A number that does not fit is rejected; 0 is valid.
    #[serde(deserialize_with = "de_max_turns")]
    pub max_turns: u32,
    pub max_seconds: f64,
    pub max_tokens: u32,
    /// Sent as JSON `reasoning_effort` on OpenAI-compatible chat requests
    /// (Ollama, LM Studio, vLLM, openai-compatible) when non-empty after trim.
    /// "" means not sent. OpenAI Responses, Anthropic, Gemini and OpenRouter
    /// never send it.
    pub reasoning_effort: String,
    /// `auto` (by provider), `pixels` or `norm1000`.
    pub coordinate_space: String,
    /// Read the front app's UI Automation tree and offer `press #N`.
    pub elements: bool,
    pub verify_done: bool,

    pub risk_threshold: f64,
    pub risk_timeout_s: f64,

    /// Live mode: end-of-speech silence before a request is sent.
    pub live_silence_ms: u32,
    /// Live mode: say "OpenDive" first unless the request reads as a command.
    pub live_wake_word: bool,

    /// Overrides of the default base URLs, by vendor.
    pub base_urls: HashMap<String, String>,
    /// Write one JSONL log per run (for `opendive replay`).
    pub log_runs: bool,
    pub onboarded: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            provider: "openrouter:google/gemini-3.1-flash-lite".into(),
            decider: "local".into(),
            stt: "gemini:gemini-3.1-flash-lite".into(),
            mode: Mode::DryRun,
            confirmations: true,
            speak: true,
            private_mode: false,
            max_edge: 1280,
            fps: 4.0,
            jpeg_quality: 70,
            change_threshold: 1.5,
            heartbeat_s: 2.0,
            max_turns: 0,
            max_seconds: 120.0,
            max_tokens: 600,
            reasoning_effort: String::new(),
            coordinate_space: "auto".into(),
            elements: true,
            verify_done: true,
            risk_threshold: 0.6,
            risk_timeout_s: 2.5,
            live_silence_ms: 700,
            live_wake_word: false,
            base_urls: HashMap::new(),
            log_runs: true,
            onboarded: false,
        }
    }
}

/// Presets offered in Settings and onboarding: (label, provider spec).
pub const PRESETS: &[(&str, &str)] = &[
    ("OpenAI", "openai:gpt-6-luna"),
    ("Anthropic", "anthropic:claude-haiku-5-5"),
    ("Google Gemini", "gemini:gemini-3.1-flash-lite"),
    ("OpenRouter", "openrouter:google/gemini-3.1-flash-lite"),
    ("Ollama (on this PC)", "ollama:qwen3-vl:8b"),
    ("LM Studio (on this PC)", "lmstudio:local-model"),
    ("Demo (no key, no network)", "fake:demo"),
];

pub const KEY_ENVS: &[(&str, &[&str])] = &[
    ("openai", &["OPENAI_API_KEY"]),
    ("anthropic", &["ANTHROPIC_API_KEY", "CLAUDE_API_KEY"]),
    ("gemini", &["GEMINI_API_KEY", "GOOGLE_API_KEY"]),
    ("openrouter", &["OPENROUTER_API_KEY"]),
    ("openai-compatible", &["OPENAI_COMPATIBLE_API_KEY"]),
    ("groq", &["GROQ_API_KEY"]),
    ("cartesia", &["CARTESIA_API_KEY"]),
    ("nvidia", &["NVIDIA_API_KEY"]),
];

/// Planner choices tried in order when the chosen one has no key.
pub const AUTO_PROVIDERS: &[&str] = &[
    "anthropic:claude-haiku-5-5",
    "gemini:gemini-3.1-flash-lite",
    "openai:gpt-6-luna",
    "openrouter:google/gemini-3.1-flash-lite",
];

/// Speech to text choices tried in order when the chosen one has no key.
pub const AUTO_STT: &[&str] = &[
    "gemini:gemini-3.1-flash-lite",
    "openai:gpt-transcribe",
    "groq:whisper-large-v3-turbo",
    "cartesia:ink-whisper",
];

/// Vendors that run without a key (on this PC, or the offline demo).
pub fn needs_key(vendor: &str) -> bool {
    !matches!(vendor, "fake" | "ollama" | "lmstudio" | "vllm" | "local")
}

pub fn default_base_url(vendor: &str) -> Option<&'static str> {
    Some(match vendor {
        "openai" => "https://api.openai.com/v1",
        "anthropic" => "https://api.anthropic.com/v1",
        "gemini" => "https://generativelanguage.googleapis.com/v1beta",
        "openrouter" => "https://openrouter.ai/api/v1",
        "ollama" => "http://localhost:11434/v1",
        "lmstudio" => "http://localhost:1234/v1",
        "vllm" => "http://localhost:8000/v1",
        "openai-compatible" => "http://localhost:8000/v1",
        _ => return None,
    })
}

/// The vendor whose key a provider uses.
pub fn key_vendor(vendor: &str) -> &str {
    match vendor {
        "claude" => "anthropic",
        "google" => "gemini",
        "ollama" | "lmstudio" | "vllm" => "openai-compatible",
        v => v,
    }
}

/// Split `vendor:model` (the model may contain colons: `ollama:qwen3:8b`).
pub fn split_spec(spec: &str) -> (String, String) {
    match spec.split_once(':') {
        Some((v, m)) => (v.trim().to_lowercase(), m.trim().to_string()),
        None => (spec.trim().to_lowercase(), String::new()),
    }
}

type KeyReader = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;
static KEY_STORE: OnceLock<KeyReader> = OnceLock::new();
static SEEN_KEYS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Where a person adds a key on this OS, for error messages.
pub fn add_key_hint(vendor: &str) -> String {
    if cfg!(windows) {
        "Open Settings > API keys from the tray menu and add one".to_string()
    } else {
        format!("Run `opendive key set {vendor}` and paste one")
    }
}

/// Install the OS key store (Windows Credential Manager, or the Linux keyring).
pub fn set_key_store(f: KeyReader) {
    let _ = KEY_STORE.set(f);
}

fn remember_key(k: &str) {
    if k.len() >= 8
        && let Ok(mut seen) = SEEN_KEYS.lock()
        && !seen.iter().any(|s| s == k)
    {
        seen.push(k.to_string());
    }
}

/// Remove known keys and key-shaped tokens from text (errors, logs).
pub fn redact(text: &str) -> String {
    let mut out = text.to_string();
    if let Ok(seen) = SEEN_KEYS.lock() {
        for k in seen.iter() {
            out = out.replace(k.as_str(), "[key]");
        }
    }
    static RULES: OnceLock<Vec<(regex_lite::Regex, &'static str)>> = OnceLock::new();
    let rules = RULES.get_or_init(|| {
        let r = |p: &str| regex_lite::Regex::new(p).unwrap();
        vec![
            // Authorization headers, whatever the scheme (or none).
            (r(r#"(?i)\b((?:proxy[_-])?authorization["']?\s*[:=]\s*["']?)((?:bearer|basic|token|digest|apikey)\s+)?[^\s"',;]{6,}"#), "${1}${2}[key]"),
            // key: value and key=value secrets in JSON, headers and logs.
            (
                r(r#"(?i)\b((?:x[_-]goog[_-]api[_-]key|x[_-]api[_-]key|x[_-]auth[_-]token|api[_-]?key|access[_-]?token|refresh[_-]?token|auth[_-]?token|id[_-]?token|client[_-]?secret|api[_-]?secret)["']?\s*[:=]\s*["']?)[^\s"',;&]{6,}"#),
                "${1}[key]",
            ),
            // Credentials in a URL, a proxy's included: scheme://user:pass@host.
            (r(r#"(?i)\b([a-z][a-z0-9+.-]*://)[^\s/@:"']+:[^\s/@"']+@"#), "${1}[key]@"),
            // Secrets in URL parameters.
            (r(r#"(?i)([?&](?:key|api[_-]?key|apikey|token|access[_-]?token|secret)=)[^&\s"'#]{6,}"#), "${1}[key]"),
            // Key-shaped tokens anywhere.
            (r(r"(sk-[A-Za-z0-9_\-]{12,}|AIza[0-9A-Za-z_\-]{20,}|Bearer\s+[A-Za-z0-9._\-]{12,})"), "[key]"),
        ]
    });
    for (re, with) in rules {
        out = re.replace_all(&out, *with).to_string();
    }
    out
}

/// Whole numbers only. 0 is the mode default. Negatives and values that do
/// not fit in `u32` are rejected so a bad setting cannot become a silent cap.
fn de_max_turns<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct MaxTurns;

    impl<'de> serde::de::Visitor<'de> for MaxTurns {
        type Value = u32;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a whole number of turns, 0 for the mode default")
        }

        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<u32, E> {
            u32::try_from(v).map_err(|_| {
                E::custom("max_turns must be 0 (the mode's default) or a whole number that fits")
            })
        }

        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<u32, E> {
            u32::try_from(v).map_err(|_| {
                if v < 0 {
                    E::custom("max_turns must be 0 (the mode's default) or more")
                } else {
                    E::custom(
                        "max_turns must be 0 (the mode's default) or a whole number that fits",
                    )
                }
            })
        }
    }

    deserializer.deserialize_any(MaxTurns)
}

impl Config {
    /// 0 means the mode default: 10 turns in Drive, 6 otherwise. Any other
    /// max_turns is used as-is in every mode.
    pub fn turn_limit(&self) -> u32 {
        if self.max_turns > 0 {
            return self.max_turns;
        }
        if self.mode == Mode::Drive { 10 } else { 6 }
    }

    pub fn path() -> PathBuf {
        data_dir().join("config.json")
    }

    /// The saved settings. A file that does not parse is moved aside to
    /// `config.json.bad` (so a later save cannot overwrite it) and the
    /// defaults are used; the error says what was wrong.
    pub fn load_checked() -> (Config, Option<String>) {
        // A blank folder would store notes and logs in the current directory.
        // Runs live under this folder; there is no separate runs_dir.
        if let Some(msg) = blank_data_dir_error(&data_dir()) {
            return (Config::default(), Some(msg));
        }
        let path = Self::path();
        let Ok(text) = std::fs::read_to_string(&path) else {
            return (Config::default(), None);
        };
        // Windows PowerShell 5 writes UTF-8 with a byte-order mark (upstream #299).
        match serde_json::from_str(text.trim_start_matches('\u{feff}')) {
            Ok(c) => (c, None),
            Err(e) => {
                let bad = path.with_extension("json.bad");
                let _ = std::fs::rename(&path, &bad);
                (
                    Config::default(),
                    Some(format!(
                        "{} could not be read ({e}); it was moved to {} and the defaults are in use",
                        path.display(),
                        bad.display()
                    )),
                )
            }
        }
    }

    pub fn load() -> Config {
        let (c, err) = Self::load_checked();
        if let Some(e) = err {
            eprintln!("{e}");
        }
        c
    }

    pub fn save(&self) -> Result<(), String> {
        let p = Self::path();
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        std::fs::write(&p, serde_json::to_string_pretty(self).unwrap()).map_err(|e| e.to_string())
    }

    /// When the planner or speech to text points at a service with no key,
    /// switch it to one that has a key. Returns a plain line per change.
    pub fn auto_pick(&mut self) -> Vec<String> {
        let me = self.clone();
        self.auto_pick_with(|v| me.api_key(v).is_some())
    }

    pub fn auto_pick_with(&mut self, has_key: impl Fn(&str) -> bool) -> Vec<String> {
        let mut notes = Vec::new();
        let ok = |spec: &str| {
            let v = split_spec(spec).0;
            !needs_key(&v) || has_key(key_vendor(&v))
        };
        if !ok(&self.provider)
            && let Some(p) = AUTO_PROVIDERS.iter().find(|p| ok(p))
        {
            notes.push(format!(
                "No key for {}, so OpenDive now uses {p}.",
                split_spec(&self.provider).0
            ));
            self.provider = p.to_string();
        }
        if !ok(&self.stt)
            && let Some(p) = AUTO_STT.iter().find(|p| ok(p))
        {
            notes.push(format!(
                "No key for {} speech to text, so OpenDive now uses {p}.",
                split_spec(&self.stt).0
            ));
            self.stt = p.to_string();
        }
        notes
    }

    /// Plain reason a request can't run yet, or None when it can.
    pub fn missing_key(&self) -> Option<String> {
        let v = split_spec(&self.provider).0;
        if needs_key(&v) && self.api_key(&v).is_none() {
            Some(format!("No API key for {v}. {}.", add_key_hint(&v)))
        } else {
            None
        }
    }

    pub fn api_key(&self, vendor: &str) -> Option<String> {
        let vendor = key_vendor(vendor);
        if let Some((_, envs)) = KEY_ENVS.iter().find(|(v, _)| *v == vendor) {
            for e in *envs {
                if let Ok(v) = std::env::var(e)
                    && !v.trim().is_empty()
                {
                    remember_key(v.trim());
                    return Some(v.trim().to_string());
                }
            }
        }
        let k = KEY_STORE
            .get()
            .and_then(|f| f(vendor))
            .filter(|k| !k.trim().is_empty())?;
        remember_key(k.trim());
        Some(k.trim().to_string())
    }

    /// Base URL for a vendor: env `OPENDIVE_<VENDOR>_BASE_URL`, then config, then default.
    /// Plain http is allowed only to this computer.
    pub fn base_url(&self, vendor: &str) -> Result<String, String> {
        let env = std::env::var(format!(
            "OPENDIVE_{}_BASE_URL",
            vendor.to_uppercase().replace('-', "_")
        ))
        .ok();
        let url = env
            .or_else(|| self.base_urls.get(vendor).cloned())
            .or_else(|| default_base_url(vendor).map(String::from))
            .ok_or_else(|| format!("no base URL for {vendor}"))?;
        let url = url.trim_end_matches('/').to_string();
        check_base_url(&url)?;
        Ok(url)
    }
}

pub fn check_base_url(url: &str) -> Result<(), String> {
    if url.starts_with("http://") {
        if !crate::http::is_loopback(url)
            && std::env::var("OPENDIVE_ALLOW_CLEARTEXT_BASE_URL").as_deref() != Ok("1")
        {
            return Err(format!(
                "{url} is unencrypted; use https:// or a server on this computer"
            ));
        }
        return Ok(());
    }
    if url.starts_with("https://") {
        Ok(())
    } else {
        Err(format!("{url} is not an http(s) URL"))
    }
}

fn blank_data_dir_error(dir: &std::path::Path) -> Option<String> {
    if dir.as_os_str().is_empty() || dir.to_string_lossy().trim().is_empty() {
        Some("data_dir cannot be blank (check OPENDIVE_HOME)".into())
    } else {
        None
    }
}

/// `%APPDATA%\OpenDive` on Windows, `~/.config/opendive` elsewhere.
/// `OPENDIVE_HOME` overrides it (tests, portable installs).
pub fn data_dir() -> PathBuf {
    if let Ok(h) = std::env::var("OPENDIVE_HOME") {
        return PathBuf::from(h);
    }
    if cfg!(windows)
        && let Ok(a) = std::env::var("APPDATA")
    {
        return PathBuf::from(a).join("OpenDive");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".config").join("opendive")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn picks_a_provider_and_speech_with_a_key() {
        let mut c = Config::default();
        let notes = c.auto_pick_with(|v| v == "anthropic" || v == "gemini");
        assert_eq!(c.provider, "anthropic:claude-haiku-5-5");
        assert_eq!(c.stt, "gemini:gemini-3.1-flash-lite");
        assert_eq!(notes.len(), 1);

        let mut c = Config::default();
        c.auto_pick_with(|v| v == "gemini");
        assert_eq!(c.provider, "gemini:gemini-3.1-flash-lite");

        let mut c = Config::default();
        c.stt = "openai:gpt-transcribe".into();
        c.auto_pick_with(|v| v == "anthropic");
        assert_eq!(c.provider, "anthropic:claude-haiku-5-5");
        assert_eq!(
            c.stt, "openai:gpt-transcribe",
            "no speech key anywhere: left alone"
        );

        let mut c = Config::default();
        c.provider = "openrouter:x".into();
        assert!(
            c.auto_pick_with(|v| v == "openrouter" || v == "gemini")
                .is_empty()
        );

        let mut c = Config::default();
        c.provider = "ollama:qwen3-vl:8b".into();
        c.auto_pick_with(|_| false);
        assert_eq!(c.provider, "ollama:qwen3-vl:8b");
    }

    #[test]
    fn specs_modes_and_urls() {
        assert_eq!(
            split_spec("ollama:qwen3:8b"),
            ("ollama".into(), "qwen3:8b".into())
        );
        assert_eq!(Mode::parse("Dry_Run"), Some(Mode::DryRun));
        assert!(check_base_url("http://localhost:11434/v1").is_ok());
        assert!(check_base_url("http://[::1]:8080/v1").is_ok());
        assert!(check_base_url("http://127.0.0.1:8080").is_ok());
        // A domain that only starts like a loopback address is not one.
        assert!(check_base_url("http://127.evil.example/v1").is_err());
        assert!(check_base_url("http://example.com/v1").is_err());
        assert!(check_base_url("https://example.com/v1").is_ok());
        let c: Config = serde_json::from_str(r#"{"mode":"drive","max_turns":3}"#).unwrap();
        assert_eq!(c.mode, Mode::Drive);
        assert_eq!(c.max_turns, 3);
        assert_eq!(c.turn_limit(), 3);
        assert_eq!(c.provider, Config::default().provider);
        assert_eq!(c.reasoning_effort, "");
    }

    #[test]
    fn turn_limit_follows_mode_unless_set() {
        let mut c = Config::default();
        assert_eq!(c.max_turns, 0);
        assert_eq!(c.reasoning_effort, "");
        for mode in [Mode::DryRun, Mode::Guide, Mode::Background] {
            c.mode = mode;
            assert_eq!(c.turn_limit(), 6, "{}", mode.name());
        }
        c.mode = Mode::Drive;
        assert_eq!(c.turn_limit(), 10);

        // An explicit limit is the same in every mode, including Drive.
        let set: Config = serde_json::from_str(r#"{"max_turns":3}"#).unwrap();
        assert_eq!(set.max_turns, 3);
        let mut set = set;
        for mode in [Mode::DryRun, Mode::Guide, Mode::Background, Mode::Drive] {
            set.mode = mode;
            assert_eq!(set.turn_limit(), 3, "{}", mode.name());
        }

        let drive: Config = serde_json::from_str(r#"{"mode":"drive"}"#).unwrap();
        assert_eq!(drive.max_turns, 0);
        assert_eq!(drive.turn_limit(), 10);
        let zero: Config = serde_json::from_str(r#"{"max_turns":0,"mode":"drive"}"#).unwrap();
        assert_eq!(zero.max_turns, 0);
        assert_eq!(zero.turn_limit(), 10);

        let neg = serde_json::from_str::<Config>(r#"{"max_turns":-1}"#);
        assert!(neg.is_err(), "negative max_turns is rejected");
        assert!(
            neg.unwrap_err().to_string().contains("must be 0"),
            "0 stays a valid sentinel"
        );
        assert!(serde_json::from_str::<Config>(r#"{"max_turns":4294967296}"#).is_err());
        assert!(serde_json::from_str::<Config>(r#"{"max_turns":1.5}"#).is_err());

        let effort: Config = serde_json::from_str(r#"{"reasoning_effort":"none"}"#).unwrap();
        assert_eq!(effort.reasoning_effort, "none");
    }

    #[test]
    fn blank_data_dir_is_an_error() {
        assert_eq!(
            blank_data_dir_error(&PathBuf::new()).as_deref(),
            Some("data_dir cannot be blank (check OPENDIVE_HOME)")
        );
        assert!(blank_data_dir_error(&PathBuf::from("   ")).is_some());
        assert!(blank_data_dir_error(&PathBuf::from(".")).is_none());
        assert!(blank_data_dir_error(&PathBuf::from("runs")).is_none());
    }

    #[test]
    fn redacts_keys() {
        remember_key("supersecretvalue123");
        assert_eq!(redact("bad key supersecretvalue123"), "bad key [key]");
        assert_eq!(
            redact("Authorization: Bearer abcdefghijklmnop"),
            "Authorization: Bearer [key]"
        );
        assert_eq!(redact("sk-proj-abcdefghijklmnop1234"), "[key]");
        assert_eq!(
            redact("authorization: Token abc123def456"),
            "authorization: Token [key]"
        );
        assert_eq!(
            redact(r#"{"x-api-key": "ant-0123456789", "model": "m"}"#),
            r#"{"x-api-key": "[key]", "model": "m"}"#
        );
        assert_eq!(
            redact("GET /v1/models?key=zzzz1111yyyy&alt=sse"),
            "GET /v1/models?key=[key]&alt=sse"
        );
        assert_eq!(
            redact("client_secret=hunter2hunter2 at 10:20:30"),
            "client_secret=[key] at 10:20:30"
        );
        assert_eq!(
            redact("proxy http://bob:hunter22@10.0.0.1:8080 refused"),
            "proxy http://[key]@10.0.0.1:8080 refused"
        );
        assert_eq!(redact("socks5://u:p@h:1080"), "socks5://[key]@h:1080");
        assert_eq!(
            redact("see https://example.com/a@b"),
            "see https://example.com/a@b"
        );
        assert_eq!(
            redact("turn 3 at 2026-12-15T10:20:30Z: key press"),
            "turn 3 at 2026-12-15T10:20:30Z: key press"
        );
    }
}
