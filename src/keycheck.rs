//! "Does this API key work?" One small, real request per vendor, chosen so
//! that it spends no tokens where the vendor allows it (fetch one model, or
//! the key's own details), with plain-English results for the Settings
//! window. Platform independent: the URL, header and verdict logic are pure
//! functions with unit tests; only [`test_key`] touches the network.
//!
//! The key never appears in a result: every error text is run through
//! `config::redact` and the key itself is replaced as well.

use std::io::Read;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::config::{Config, KEY_ENVS, PRESETS, key_vendor, redact, split_spec};

/// The vendors whose keys the Settings window manages:
/// (id, label, default test model). The model is only a fallback: see
/// [`test_model_for`]. Cartesia is checked by listing voices, so it needs none.
pub const KEY_VENDORS: &[(&str, &str, &str)] = &[
    ("openai", "OpenAI", "gpt-6-luna"),
    ("anthropic", "Anthropic", "claude-haiku-5-5"),
    ("gemini", "Google Gemini", "gemini-3.1-flash-lite"),
    ("openrouter", "OpenRouter", "google/gemini-3.1-flash-lite"),
    ("groq", "Groq", "llama-3.1-8b-instant"),
    ("cartesia", "Cartesia", ""),
    ("nvidia", "NVIDIA", "google/gemma-3-4b-it"),
];

/// Local and custom OpenAI-compatible endpoints managed in Settings:
/// (id, label, default base URL).
pub const LOCAL_VENDORS: &[(&str, &str, &str)] = &[
    ("ollama", "Ollama (Local)", "http://localhost:11434/v1"),
    ("lmstudio", "LM Studio (Local)", "http://localhost:1234/v1"),
    ("vllm", "vLLM (Local)", "http://localhost:8000/v1"),
    (
        "openai-compatible",
        "OpenAI-Compatible (Custom)",
        "http://localhost:8000/v1",
    ),
];

/// Input placeholder shown in the Settings UI for each API vendor.
pub fn placeholder_for(vendor: &str) -> &'static str {
    match vendor {
        "openai" => "sk-...  Paste OpenAI API key",
        "anthropic" => "sk-ant-...  Paste Anthropic API key",
        "gemini" => "AIza...  Paste Google Gemini API key",
        "openrouter" => "sk-or-...  Paste OpenRouter API key",
        "groq" => "gsk_...  Paste Groq API key",
        "cartesia" => "sk_car_...  Paste Cartesia API key",
        "nvidia" => "nvapi-...  Paste NVIDIA API key",
        "ollama" => "http://localhost:11434/v1",
        "lmstudio" => "http://localhost:1234/v1",
        "vllm" => "http://localhost:8000/v1",
        "openai-compatible" => "https://your-endpoint/v1",
        _ => "Paste API key",
    }
}

/// Anthropic's API version header, as `providers.rs` sends it.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Cartesia's API version header (docs.cartesia.ai, December 2026).
pub const CARTESIA_VERSION: &str = "2026-03-01";
/// Each check gives up after this long.
pub const TIMEOUT: Duration = Duration::from_secs(8);

/// The outcome of one key or endpoint check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyStatus {
    /// The vendor accepted the key (and knows the model, where one was checked).
    Working,
    /// 401/403, or Gemini's 400 API_KEY_INVALID.
    InvalidKey,
    /// The key is fine but the vendor doesn't know the model.
    BadModel,
    /// HTTP 429: rate limit reached or quota exhausted.
    RateLimited,
    /// HTTP 402: account out of credit.
    OutOfCredit,
    /// No answer from the vendor; the text says why ("timed out", "connection refused").
    Network(String),
    /// There is no key to test.
    NoKey,
    /// Any other answer, already in plain words and redacted.
    Other(String),
}

impl KeyStatus {
    pub fn is_working(&self) -> bool {
        matches!(self, KeyStatus::Working)
    }

    /// Short status badge for the Settings UI ("Online", "Offline", "Rate limit reached", ...).
    pub fn badge(&self) -> &'static str {
        match self {
            KeyStatus::Working => "Online",
            KeyStatus::InvalidKey => "Invalid key",
            KeyStatus::BadModel => "Bad model",
            KeyStatus::RateLimited => "Rate limit reached",
            KeyStatus::OutOfCredit => "Out of credit",
            KeyStatus::Network(why) if why.contains("timed out") => "No response",
            KeyStatus::Network(_) => "Offline",
            KeyStatus::NoKey => "Not set",
            KeyStatus::Other(_) => "Error",
        }
    }

    /// One line for the user, e.g. "Online", "Offline — timed out", "Rate limit reached (429)".
    pub fn message(&self, vendor_label: &str, model: &str) -> String {
        match self {
            KeyStatus::Working => "Online".into(),
            KeyStatus::InvalidKey => format!("Invalid key — {vendor_label} rejected it"),
            KeyStatus::BadModel if model.is_empty() => {
                format!("{vendor_label} doesn't know that model")
            }
            KeyStatus::BadModel => format!("{vendor_label} doesn't know '{model}'"),
            KeyStatus::RateLimited => "Rate limit reached (429)".into(),
            KeyStatus::OutOfCredit => "Out of credit (402)".into(),
            KeyStatus::Network(why) if why.is_empty() => {
                format!("Offline — {vendor_label} did not respond")
            }
            KeyStatus::Network(why) => format!("Offline — {why}"),
            KeyStatus::NoKey => "Not set".into(),
            KeyStatus::Other(s) => format!("{vendor_label}: {s}"),
        }
    }
}

/// The label of a vendor id ("anthropic" -> "Anthropic").
pub fn vendor_label(vendor: &str) -> &str {
    KEY_VENDORS
        .iter()
        .find(|(id, _, _)| *id == vendor)
        .map(|(_, l, _)| *l)
        .unwrap_or(vendor)
}

/// The environment variable a vendor's key currently comes from, if any
/// (only the variables the app itself reads, `config::KEY_ENVS`).
pub fn env_source(vendor: &str) -> Option<&'static str> {
    let vendor = key_vendor(vendor);
    let (_, envs) = KEY_ENVS.iter().find(|(v, _)| *v == vendor)?;
    envs.iter()
        .copied()
        .find(|e| std::env::var(e).is_ok_and(|v| !v.trim().is_empty()))
}

/// The model a check uses when nothing better is known: the matching preset
/// in `config::PRESETS` (kept current by whoever updates presets), else the
/// table above.
pub fn default_test_model(vendor: &str) -> String {
    for (_, spec) in PRESETS {
        let (v, m) = split_spec(spec);
        if key_vendor(&v) == vendor && !m.is_empty() {
            return m;
        }
    }
    KEY_VENDORS
        .iter()
        .find(|(id, _, _)| *id == vendor)
        .map(|(_, _, m)| m.to_string())
        .unwrap_or_default()
}

/// The model to check for a vendor: the one the user's settings actually use
/// with that vendor's key (planner, then decider, then speech to text), else
/// [`default_test_model`]. Cartesia has none.
pub fn test_model_for(vendor: &str, cfg: &Config) -> String {
    if vendor == "cartesia" {
        return String::new();
    }
    for spec in [&cfg.provider, &cfg.decider, &cfg.stt] {
        let (v, m) = split_spec(spec);
        if key_vendor(&v) == vendor && !m.is_empty() {
            return m;
        }
    }
    default_test_model(vendor)
}

/// Base URLs for vendors `config::default_base_url` doesn't know.
pub fn extra_base_url(vendor: &str) -> Option<&'static str> {
    Some(match vendor {
        "groq" => "https://api.groq.com/openai/v1",
        "cartesia" => "https://api.cartesia.ai",
        "nvidia" => "https://integrate.api.nvidia.com/v1",
        _ => return None,
    })
}

/// The base URL to check against: the user's override (env or config) or
/// the default, as the app itself would use it.
pub fn base_for(vendor: &str, cfg: &Config) -> Result<String, String> {
    match cfg.base_url(vendor) {
        Ok(u) => Ok(u),
        Err(e) if e.starts_with("no base URL") => extra_base_url(vendor)
            .map(String::from)
            .ok_or_else(|| format!("no base URL for {vendor}")),
        Err(e) => Err(e),
    }
}

/// One HTTP request of a check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
    /// A JSON body (POST only).
    pub body: Option<String>,
}

impl Probe {
    fn get(url: String, headers: Vec<(&'static str, String)>) -> Probe {
        Probe {
            method: "GET",
            url,
            headers,
            body: None,
        }
    }
}

/// Percent-encode a model id for a URL path. Slashes stay (OpenRouter and
/// Groq ids contain them); anything that could end the path (?, #, spaces…)
/// is escaped.
pub fn encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/:@".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn bearer(key: &str) -> (&'static str, String) {
    ("Authorization", format!("Bearer {key}"))
}

/// The requests that check `key` for `vendor` (and `model`, where the
/// vendor lets one GET check it), in order. `base` has no trailing slash.
pub fn probes(vendor: &str, key: &str, model: &str, base: &str) -> Result<Vec<Probe>, String> {
    let base = base.trim_end_matches('/');
    let model = model.trim();
    Ok(match vendor {
        // OpenAI-style: retrieve one model (or list them). No tokens.
        "openai" | "groq" | "openai-compatible" => {
            let url = if model.is_empty() {
                format!("{base}/models")
            } else {
                format!("{base}/models/{}", encode_path(model))
            };
            vec![Probe::get(url, vec![bearer(key)])]
        }
        "anthropic" => {
            let url = if model.is_empty() {
                format!("{base}/models?limit=1")
            } else {
                format!("{base}/models/{}", encode_path(model))
            };
            vec![Probe::get(
                url,
                vec![
                    ("x-api-key", key.to_string()),
                    ("anthropic-version", ANTHROPIC_VERSION.to_string()),
                ],
            )]
        }
        "gemini" => {
            let m = model.strip_prefix("models/").unwrap_or(model);
            let url = if m.is_empty() {
                format!("{base}/models?pageSize=1")
            } else {
                format!("{base}/models/{}", encode_path(m))
            };
            // The header, not ?key=, so the key never sits in a URL.
            vec![Probe::get(url, vec![("x-goog-api-key", key.to_string())])]
        }
        // The key's own details, then the model's endpoints (404 when the
        // model doesn't exist). Both need the key; neither spends credit.
        "openrouter" => {
            let mut v = vec![Probe::get(format!("{base}/key"), vec![bearer(key)])];
            // ":free", ":nitro"… are variants of the same model page.
            let m = model.split(':').next().unwrap_or("");
            if m.contains('/') {
                v.push(Probe::get(
                    format!("{base}/models/{}/endpoints", encode_path(m)),
                    vec![bearer(key)],
                ));
            }
            v
        }
        // The cheapest authenticated call: one voice.
        "cartesia" => vec![Probe::get(
            format!("{base}/voices?limit=1"),
            vec![
                bearer(key),
                ("Cartesia-Version", CARTESIA_VERSION.to_string()),
            ],
        )],
        // NVIDIA's model list answers without checking the key, so the only
        // real check is a one-token chat request.
        "nvidia" => {
            let m = if model.is_empty() {
                default_test_model("nvidia")
            } else {
                model.to_string()
            };
            let body = serde_json::json!({
                "model": m,
                "messages": [{"role": "user", "content": "hi"}],
                "max_tokens": 1,
                "stream": false,
            });
            vec![Probe {
                method: "POST",
                url: format!("{base}/chat/completions"),
                headers: vec![bearer(key), ("Content-Type", "application/json".into())],
                body: Some(body.to_string()),
            }]
        }
        other => return Err(format!("OpenDive can't test {other} keys")),
    })
}

/// A short, plain reason for a transport error ("timed out", "connection refused").
pub fn network_reason(err: &str) -> String {
    let l = err.to_lowercase();
    if l.contains("timed out") || l.contains("timeout") {
        "no response (timed out)".into()
    } else if l.contains("dns")
        || l.contains("resolve")
        || l.contains("lookup")
        || l.contains("no such host")
        || l.contains("name or service not known")
    {
        "offline (DNS unreachable)".into()
    } else if l.contains("refused") {
        "connection refused".into()
    } else if l.contains("tls") || l.contains("certificate") || l.contains("handshake") {
        "TLS handshake failed".into()
    } else if l.contains("proxy") {
        "proxy refused connection".into()
    } else if l.contains("reset") || l.contains("broken pipe") || l.contains("eof") {
        "no response (connection closed)".into()
    } else {
        let t: String = redact(err.trim()).chars().take(120).collect();
        t
    }
}

/// The vendor's own error message from a JSON body, or the start of the body.
fn body_message(body: &str) -> String {
    let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
    let msg = parsed
        .as_ref()
        .and_then(|v| {
            let e = v.get("error").unwrap_or(v);
            e.get("message")
                .or_else(|| e.get("detail"))
                .and_then(|m| m.as_str())
                .map(String::from)
                .or_else(|| e.as_str().map(String::from))
        })
        .unwrap_or_else(|| body.trim().to_string());
    let one_line = msg.split_whitespace().collect::<Vec<_>>().join(" ");
    let t: String = redact(&one_line).chars().take(140).collect();
    t
}

/// The verdict for an HTTP answer. `status` None means there was no answer;
/// `body` then holds the transport error.
pub fn classify(status: Option<u16>, body: &str) -> KeyStatus {
    let Some(code) = status else {
        return KeyStatus::Network(network_reason(body));
    };
    let lower = body.to_lowercase();
    let bad_key = lower.contains("api_key_invalid")
        || lower.contains("api key not valid")
        || lower.contains("invalid api key")
        || lower.contains("invalid_api_key")
        || lower.contains("incorrect api key")
        || lower.contains("invalid x-api-key");
    let about_model = lower.contains("model");
    let bad_model = about_model
        && (lower.contains("not found")
            || lower.contains("not_found")
            || lower.contains("does not exist")
            || lower.contains("not exist")
            || lower.contains("invalid model")
            || lower.contains("unknown model")
            || lower.contains("model_not_found")
            || lower.contains("not a valid model")
            || lower.contains("decommissioned")
            || lower.contains("end of life")
            || lower.contains("end-of-life")
            || lower.contains("has reached")
            || lower.contains("retired")
            || lower.contains("deprecated")
            || lower.contains("no longer available"));
    match code {
        200..=299 => KeyStatus::Working,
        401 | 403 => KeyStatus::InvalidKey,
        404 | 410 => KeyStatus::BadModel,
        400 if bad_key => KeyStatus::InvalidKey,
        400 | 422 if bad_model => KeyStatus::BadModel,
        402 => KeyStatus::OutOfCredit,
        429 => KeyStatus::RateLimited,
        300..=399 => KeyStatus::Other(format!("unexpected redirect ({code}); check the base URL")),
        500..=599 => KeyStatus::Other(format!("no valid response (server error {code})")),
        _ => {
            let m = body_message(body);
            if m.is_empty() {
                KeyStatus::Other(format!("unexpected answer ({code})"))
            } else {
                KeyStatus::Other(format!("{m} ({code})"))
            }
        }
    }
}

/// `text` without the key or anything key-shaped.
fn scrub(text: &str, key: &str) -> String {
    let mut t = redact(text);
    if key.len() >= 4 {
        t = t.replace(key, "[key]");
    }
    t
}

fn scrub_status(s: KeyStatus, key: &str) -> KeyStatus {
    match s {
        KeyStatus::Network(m) => KeyStatus::Network(scrub(&m, key)),
        KeyStatus::Other(m) => KeyStatus::Other(scrub(&m, key)),
        s => s,
    }
}

fn build_agent(env_proxy: bool) -> ureq::Agent {
    let mut b = ureq::AgentBuilder::new()
        .timeout_connect(TIMEOUT)
        .timeout(TIMEOUT)
        // A redirect could carry the key's header to another host.
        .redirects(0)
        .user_agent(concat!("opendive/", env!("CARGO_PKG_VERSION")))
        .try_proxy_from_env(env_proxy);
    if let Ok(tls) = native_tls::TlsConnector::new() {
        b = b.tls_connector(Arc::new(tls));
    }
    b.build()
}

/// Short-timeout agents; servers on this computer never go through a proxy.
fn agent(url: &str) -> &'static ureq::Agent {
    static REMOTE: OnceLock<ureq::Agent> = OnceLock::new();
    static LOCAL: OnceLock<ureq::Agent> = OnceLock::new();
    if crate::http::is_loopback(url) {
        LOCAL.get_or_init(|| build_agent(false))
    } else {
        REMOTE.get_or_init(|| build_agent(true))
    }
}

fn read_body(resp: ureq::Response) -> String {
    let mut s = String::new();
    let _ = resp.into_reader().take(64 << 10).read_to_string(&mut s);
    s
}

/// Run one probe: (status, body), or (None, transport error).
fn run(p: &Probe) -> (Option<u16>, String) {
    let mut r = agent(&p.url).request(p.method, &p.url);
    for (k, v) in &p.headers {
        r = r.set(k, v);
    }
    let res = match &p.body {
        Some(b) => r.send_string(b),
        None => r.call(),
    };
    match res {
        Ok(resp) => {
            let code = resp.status();
            (Some(code), read_body(resp))
        }
        Err(ureq::Error::Status(code, resp)) => (Some(code), read_body(resp)),
        Err(ureq::Error::Transport(t)) => (None, t.to_string()),
    }
}

fn run_probes(vendor: &str, key: &str, model: &str, base: &str) -> KeyStatus {
    let list = match probes(vendor, key, model, base) {
        Ok(l) => l,
        Err(e) => return KeyStatus::Other(e),
    };
    for p in &list {
        let (status, body) = run(p);
        let verdict = classify(status, &body);
        if !verdict.is_working() {
            return scrub_status(verdict, key);
        }
    }
    KeyStatus::Working
}

/// Extract usable chat model IDs from an OpenAI-style `/models` JSON payload,
/// preferring small/fast chat models first.
pub fn pick_available_nvidia_models(body: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    let Some(arr) = v.get("data").and_then(|d| d.as_array()) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = arr
        .iter()
        .filter_map(|item| item.get("id").and_then(|x| x.as_str()).map(String::from))
        .filter(|id| {
            let l = id.to_lowercase();
            !(l.contains("embed")
                || l.contains("nvclip")
                || l.contains("rerank")
                || l.contains("retriever")
                || l.contains("pii")
                || l.contains("guard")
                || l.contains("detector")
                || l.contains("translate")
                || l.contains("calibration"))
        })
        .collect();

    const PREFERRED: &[&str] = &[
        "google/gemma-3-4b-it",
        "nvidia/nemotron-3.5-bolt-e4b",
        "google/gemma-3-12b-it",
        "nvidia/nemotron-3.5-decision-8b",
        "qwen/qwen4-35b-a3b",
    ];
    let mut out = Vec::with_capacity(ids.len());
    for &p in PREFERRED {
        if let Some(pos) = ids.iter().position(|x| x == p) {
            out.push(ids.remove(pos));
        }
    }
    out.extend(ids);
    out
}

fn discover_nvidia_models(base: &str, key: &str) -> Vec<String> {
    let base = base.trim_end_matches('/');
    let p = Probe::get(format!("{base}/models"), vec![bearer(key)]);
    let (status, body) = run(&p);
    if matches!(status, Some(200..=299)) {
        pick_available_nvidia_models(&body)
    } else {
        Vec::new()
    }
}

/// Check `key` for `vendor` with the smallest real request (see [`probes`]).
/// If the default/configured model is missing or retired, automatically falls
/// back to an available model from the vendor's `/models` endpoint.
/// Blocking, up to about 8 seconds per request; call it off the UI thread.
pub fn test_key(vendor: &str, key: &str, model: &str, cfg: &Config) -> KeyStatus {
    let key = key.trim();
    if key.is_empty() {
        return KeyStatus::NoKey;
    }
    let base = match base_for(vendor, cfg) {
        Ok(b) => b,
        Err(e) => return KeyStatus::Other(scrub(&e, key)),
    };
    let verdict = run_probes(vendor, key, model, &base);
    if verdict != KeyStatus::BadModel {
        return verdict;
    }

    if vendor == "nvidia" {
        let tried = model.trim();
        let candidates = discover_nvidia_models(&base, key);
        for cand in candidates.into_iter().filter(|c| c != tried).take(4) {
            let v = run_probes(vendor, key, &cand, &base);
            if v != KeyStatus::BadModel {
                return v;
            }
        }
        return verdict;
    }

    if !model.trim().is_empty()
        && matches!(
            vendor,
            "openai" | "anthropic" | "gemini" | "groq" | "openrouter" | "openai-compatible"
        )
    {
        return run_probes(vendor, key, "", &base);
    }

    verdict
}

/// Check a local or OpenAI-compatible endpoint (`GET {base}/models`).
/// Blocking; call off the UI thread.
pub fn test_endpoint(base_url: &str, key: Option<&str>) -> KeyStatus {
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return KeyStatus::NoKey;
    }
    let mut headers = Vec::new();
    let k_trimmed = key.map(str::trim).filter(|s| !s.is_empty());
    if let Some(k) = k_trimmed {
        headers.push(bearer(k));
    }
    let p = Probe::get(format!("{base}/models"), headers);
    let (status, body) = run(&p);
    let verdict = classify(status, &body);
    match k_trimmed {
        Some(k) => scrub_status(verdict, k),
        None => verdict,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header<'a>(p: &'a Probe, name: &str) -> Option<&'a str> {
        p.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn openai_style_probes() {
        let p = probes("openai", "k1", "gpt-6-luna", "https://api.openai.com/v1/").unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].method, "GET");
        assert_eq!(p[0].url, "https://api.openai.com/v1/models/gpt-6-luna");
        assert_eq!(header(&p[0], "authorization"), Some("Bearer k1"));
        let p = probes("openai", "k1", "", "https://api.openai.com/v1").unwrap();
        assert_eq!(p[0].url, "https://api.openai.com/v1/models");
        let p = probes(
            "groq",
            "k2",
            "openai/gpt-oss-20b",
            extra_base_url("groq").unwrap(),
        )
        .unwrap();
        assert_eq!(
            p[0].url,
            "https://api.groq.com/openai/v1/models/openai/gpt-oss-20b"
        );
    }

    #[test]
    fn anthropic_probe() {
        let p = probes(
            "anthropic",
            "k",
            "claude-haiku-5-5",
            "https://api.anthropic.com/v1",
        )
        .unwrap();
        assert_eq!(
            p[0].url,
            "https://api.anthropic.com/v1/models/claude-haiku-5-5"
        );
        assert_eq!(header(&p[0], "x-api-key"), Some("k"));
        assert_eq!(header(&p[0], "anthropic-version"), Some("2023-06-01"));
        assert_eq!(header(&p[0], "authorization"), None);
    }

    #[test]
    fn gemini_probe_uses_the_header_not_the_url() {
        let base = "https://generativelanguage.googleapis.com/v1beta";
        let p = probes("gemini", "AIzaXYZ", "models/gemini-3.1-flash-lite", base).unwrap();
        assert_eq!(p[0].url, format!("{base}/models/gemini-3.1-flash-lite"));
        assert!(!p[0].url.contains("key="));
        assert_eq!(header(&p[0], "x-goog-api-key"), Some("AIzaXYZ"));
    }

    #[test]
    fn openrouter_probes_key_then_model() {
        let base = "https://openrouter.ai/api/v1";
        let p = probes("openrouter", "k", "google/gemma-4:free", base).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].url, format!("{base}/key"));
        assert_eq!(p[1].url, format!("{base}/models/google/gemma-4/endpoints"));
        assert_eq!(header(&p[1], "authorization"), Some("Bearer k"));
        assert_eq!(probes("openrouter", "k", "", base).unwrap().len(), 1);
    }

    #[test]
    fn cartesia_and_nvidia_probes() {
        let p = probes("cartesia", "ck", "", extra_base_url("cartesia").unwrap()).unwrap();
        assert_eq!(p[0].url, "https://api.cartesia.ai/voices?limit=1");
        assert_eq!(header(&p[0], "authorization"), Some("Bearer ck"));
        assert_eq!(header(&p[0], "cartesia-version"), Some(CARTESIA_VERSION));

        let p = probes(
            "nvidia",
            "nk",
            "meta/llama-3.1-8b-instruct",
            extra_base_url("nvidia").unwrap(),
        )
        .unwrap();
        assert_eq!(p[0].method, "POST");
        assert_eq!(
            p[0].url,
            "https://integrate.api.nvidia.com/v1/chat/completions"
        );
        let body: serde_json::Value = serde_json::from_str(p[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(body["max_tokens"], 1);
        assert_eq!(body["model"], "meta/llama-3.1-8b-instruct");
        assert!(probes("nope", "k", "", "https://x").is_err());
    }

    #[test]
    fn model_ids_cannot_break_the_url() {
        assert_eq!(encode_path("a b?c#d&e"), "a%20b%3Fc%23d%26e");
        assert_eq!(encode_path("google/gemini-3:x"), "google/gemini-3:x");
        let p = probes("openai", "k", "x?y=1", "https://api.openai.com/v1").unwrap();
        assert_eq!(p[0].url, "https://api.openai.com/v1/models/x%3Fy%3D1");
    }

    #[test]
    fn base_urls() {
        let cfg = Config::default();
        assert_eq!(
            base_for("groq", &cfg).unwrap(),
            "https://api.groq.com/openai/v1"
        );
        assert_eq!(
            base_for("anthropic", &cfg).unwrap(),
            "https://api.anthropic.com/v1"
        );
        assert!(base_for("nope", &cfg).is_err());
        let mut cfg = Config::default();
        cfg.base_urls
            .insert("nvidia".into(), "https://example.com/v1/".into());
        assert_eq!(base_for("nvidia", &cfg).unwrap(), "https://example.com/v1");
        cfg.base_urls
            .insert("nvidia".into(), "http://example.com/v1".into());
        assert!(base_for("nvidia", &cfg).is_err());
    }

    #[test]
    fn classify_cases() {
        assert_eq!(classify(Some(200), "{}"), KeyStatus::Working);
        assert_eq!(classify(Some(204), ""), KeyStatus::Working);
        assert_eq!(classify(Some(401), "nope"), KeyStatus::InvalidKey);
        assert_eq!(classify(Some(403), "{}"), KeyStatus::InvalidKey);
        assert_eq!(classify(Some(404), "{}"), KeyStatus::BadModel);
        let gemini = r#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT","details":[{"reason":"API_KEY_INVALID"}]}}"#;
        assert_eq!(classify(Some(400), gemini), KeyStatus::InvalidKey);
        let model =
            r#"{"error":{"message":"The model `gpt-x` does not exist","code":"model_not_found"}}"#;
        assert_eq!(classify(Some(400), model), KeyStatus::BadModel);
        assert_eq!(
            classify(Some(400), r#"{"error":"invalid model id"}"#),
            KeyStatus::BadModel
        );
        assert!(matches!(
            classify(Some(400), r#"{"error":{"message":"bad request"}}"#),
            KeyStatus::Other(m) if m == "bad request (400)"
        ));
        assert_eq!(
            classify(
                Some(400),
                r#"{"error":{"message":"The model 'meta/llama-3.1-8b-instruct' has reached end of life"}}"#
            ),
            KeyStatus::BadModel
        );
        assert_eq!(classify(Some(410), ""), KeyStatus::BadModel);
        assert_eq!(classify(Some(429), ""), KeyStatus::RateLimited);
        assert_eq!(classify(Some(402), ""), KeyStatus::OutOfCredit);
        assert!(matches!(classify(Some(503), ""), KeyStatus::Other(m) if m.contains("503")));
        assert_eq!(
            classify(
                None,
                "api.anthropic.com: Network Error: timed out reading response"
            ),
            KeyStatus::Network("no response (timed out)".into())
        );
        assert_eq!(
            classify(None, "Dns Failed: resolve dns name 'x'"),
            KeyStatus::Network("offline (DNS unreachable)".into())
        );
    }

    #[test]
    fn other_never_shows_a_key() {
        let body = r#"{"error":{"message":"Incorrect thing sk-proj-abcdefghijklmnop1234 here"}}"#;
        let s = scrub_status(classify(Some(418), body), "sk-proj-abcdefghijklmnop1234");
        assert!(matches!(&s, KeyStatus::Other(m) if !m.contains("abcdefghij")));
        let s = scrub_status(KeyStatus::Other("got mykey123 back".into()), "mykey123");
        assert_eq!(s, KeyStatus::Other("got [key] back".into()));
    }

    #[test]
    fn messages() {
        assert_eq!(KeyStatus::Working.message("Anthropic", "m"), "Online");
        assert_eq!(KeyStatus::Working.badge(), "Online");
        assert_eq!(
            KeyStatus::InvalidKey.message("Anthropic", "m"),
            "Invalid key — Anthropic rejected it"
        );
        assert_eq!(
            KeyStatus::BadModel.message("Anthropic", "x"),
            "Anthropic doesn't know 'x'"
        );
        assert_eq!(
            KeyStatus::RateLimited.message("Anthropic", ""),
            "Rate limit reached (429)"
        );
        assert_eq!(KeyStatus::RateLimited.badge(), "Rate limit reached");
        assert_eq!(
            KeyStatus::Network("no response (timed out)".into()).badge(),
            "No response"
        );
        assert_eq!(
            KeyStatus::Network("connection refused".into()).badge(),
            "Offline"
        );
        assert_eq!(
            KeyStatus::Network("no response (timed out)".into()).message("Anthropic", ""),
            "Offline — no response (timed out)"
        );
        assert_eq!(KeyStatus::NoKey.message("Groq", ""), "Not set");
    }

    #[test]
    fn test_models_and_table() {
        assert_eq!(KEY_VENDORS.len(), 7);
        for (id, label, _) in KEY_VENDORS {
            assert_eq!(vendor_label(id), *label);
        }
        // Presets win over the table where they cover the vendor.
        let (_, anthropic) = PRESETS
            .iter()
            .find(|(_, s)| s.starts_with("anthropic:"))
            .unwrap();
        assert_eq!(default_test_model("anthropic"), split_spec(anthropic).1);
        assert_eq!(default_test_model("groq"), "llama-3.1-8b-instant");
        let cfg = Config {
            provider: "claude:claude-sonnet-x".into(),
            ..Config::default()
        };
        assert_eq!(test_model_for("anthropic", &cfg), "claude-sonnet-x");
        assert_eq!(test_model_for("cartesia", &cfg), "");
        assert_eq!(test_key("openai", "  ", "m", &cfg), KeyStatus::NoKey);
    }

    #[test]
    fn picks_available_nvidia_chat_models() {
        let body = r#"{"data":[
            {"id":"nvidia/embed-qa-4"},
            {"id":"nvidia/nvclip"},
            {"id":"qwen/qwen4-35b-a3b"},
            {"id":"google/gemma-3-4b-it"},
            {"id":"nvidia/llama-3.1-nemotron-safety-guard-8b-v3"}
        ]}"#;
        let picked = pick_available_nvidia_models(body);
        assert_eq!(picked, vec!["google/gemma-3-4b-it", "qwen/qwen4-35b-a3b"]);
    }
}
