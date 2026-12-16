//! Voice: WAV encoding, an energy voice detector, and speech to text.
//!
//! STT backends (one `vendor:model` string; an empty model takes the
//! vendor's default from [`STT_VENDORS`]):
//! - `openai:<model>` and any OpenAI-compatible `/audio/transcriptions`
//!   (`openai-compatible:`, `vllm:` ...)
//! - `groq:<model>` Groq's OpenAI-compatible endpoint
//! - `cartesia:<model>` Cartesia batch `/stt`
//! - `nvidia:<model>` NVIDIA speech NIM over HTTPS (hosted or self-hosted)
//! - `gemini:<model>` generateContent with inline WAV
//! - `fake:<text>` returns the text (tests)

use serde_json::{Value, json};

use crate::config::{Config, check_base_url, split_spec};
use crate::http::post_bytes;
use crate::image::base64;

pub const RATE: u32 = 16_000;

/// 16-bit mono PCM -> a WAV file.
pub fn wav(samples: &[i16], rate: u32) -> Vec<u8> {
    let data = samples.len() as u32 * 2;
    let mut out = Vec::with_capacity(44 + data as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

pub fn rms_dbfs(pcm: &[i16]) -> f64 {
    if pcm.is_empty() {
        return -120.0;
    }
    let acc: f64 = pcm.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>() / pcm.len() as f64;
    if acc <= 0.0 {
        -120.0
    } else {
        20.0 * (acc.sqrt() / 32768.0).log10()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum VadEvent {
    Start,
    /// The whole utterance, once it ends.
    End(Vec<i16>),
}

/// Energy VAD with an adaptive noise floor and hangover.
///
/// Silence for `hangover_ms` ends the utterance. So does a steady sound that
/// stays at least `noise_escape_db` under the loudest chunk of this utterance
/// and within `noise_steady_db` of one level for `noise_escape_ms`. Speech
/// rises and falls by more than that, so it is not taken for that noise.
/// Dips between quiet syllables can fall below the speech gate: a dip more
/// than `noise_steady_db` under the run's level for 40 ms or more breaks the
/// run, while a shorter or shallower one neither counts nor erases it.
/// `noise_escape_ms` of 0 turns the escape off.
pub struct EnergyVad {
    pub rate: u32,
    pub margin_db: f64,
    pub min_db: f64,
    pub start_ms: u32,
    pub hangover_ms: u32,
    pub noise_escape_ms: u32,
    pub noise_escape_db: f64,
    pub noise_steady_db: f64,
    pub max_utterance_s: f64,
    pub noise_db: f64,
    voiced: u64,
    silent: u64,
    steady_samples: u64,
    steady_lo: f64,
    steady_hi: f64,
    /// Samples of the current deep dip under the steady run's level.
    dip_samples: u64,
    peak_db: f64,
    active: bool,
    buf: Vec<i16>,
    pre: Vec<Vec<i16>>,
}

impl EnergyVad {
    pub fn new(hangover_ms: u32) -> Self {
        EnergyVad {
            rate: RATE,
            margin_db: 12.0,
            min_db: -45.0,
            start_ms: 90,
            hangover_ms,
            noise_escape_ms: 750,
            noise_escape_db: 10.0,
            noise_steady_db: 6.0,
            max_utterance_s: 20.0,
            noise_db: -60.0,
            voiced: 0,
            silent: 0,
            steady_samples: 0,
            steady_lo: 0.0,
            steady_hi: 0.0,
            dip_samples: 0,
            peak_db: -120.0,
            active: false,
            buf: Vec::new(),
            pre: Vec::new(),
        }
    }

    pub fn active(&self) -> bool {
        self.active
    }

    pub fn feed(&mut self, pcm: &[i16]) -> Vec<VadEvent> {
        let n = pcm.len() as u64;
        let db = rms_dbfs(pcm);
        let voiced = db > self.min_db.max(self.noise_db + self.margin_db);
        if !voiced && !self.active {
            self.noise_db = 0.95 * self.noise_db + 0.05 * db;
        }
        let mut out = Vec::new();
        if !self.active {
            self.pre.push(pcm.to_vec());
            if self.pre.len() > 10 {
                self.pre.remove(0);
            }
            self.voiced = if voiced { self.voiced + n } else { 0 };
            self.peak_db = if voiced { self.peak_db.max(db) } else { -120.0 };
            if self.voiced * 1000 >= self.start_ms as u64 * self.rate as u64 {
                self.active = true;
                self.silent = 0;
                self.steady_samples = 0;
                self.dip_samples = 0;
                self.buf = self.pre.concat();
                out.push(VadEvent::Start);
            }
            return out;
        }
        self.buf.extend_from_slice(pcm);
        if voiced {
            self.peak_db = self.peak_db.max(db);
        }
        self.silent = if voiced { 0 } else { self.silent + n };
        self.steady(db, voiced, n);
        let escaped = self.noise_escape_ms > 0
            && self.steady_samples * 1000 >= self.noise_escape_ms as u64 * self.rate as u64;
        if escaped {
            // That steady sound is the room now: the next request has to rise
            // above it, and the noise alone opens nothing.
            self.noise_db = self.noise_db.max(self.steady_hi);
        }
        if self.silent * 1000 >= self.hangover_ms as u64 * self.rate as u64
            || escaped
            || self.buf.len() as f64 / self.rate as f64 >= self.max_utterance_s
        {
            out.push(VadEvent::End(std::mem::take(&mut self.buf)));
            self.active = false;
            self.voiced = 0;
            self.peak_db = -120.0;
            self.pre.clear();
        }
        out
    }

    /// Track a run of quiet, steady sound. Silence does not extend it: the
    /// hangover handles silence. Counts samples, like the rest of `feed`.
    fn steady(&mut self, db: f64, voiced: bool, samples: u64) {
        if !voiced && self.steady_samples > 0 {
            // A hum can drift across the gate. Only a sustained dip well below
            // its level separates the similar peaks of quiet syllables.
            let level = (self.steady_lo + self.steady_hi) / 2.0;
            if level - db > self.noise_steady_db {
                self.dip_samples += samples;
                if self.dip_samples * 1000 >= 40 * self.rate as u64 {
                    self.steady_samples = 0;
                }
                return;
            }
        }
        self.dip_samples = 0;
        if !voiced {
            return;
        }
        if db > self.peak_db - self.noise_escape_db {
            self.steady_samples = 0; // still up with the speech: not noise
            return;
        }
        let lo = self.steady_lo.min(db);
        let hi = self.steady_hi.max(db);
        if self.steady_samples > 0 && hi - lo <= self.noise_steady_db {
            self.steady_lo = lo;
            self.steady_hi = hi;
            self.steady_samples += samples;
        } else {
            // The first quiet chunk, or the level moved: a new run starts here.
            self.steady_lo = db;
            self.steady_hi = db;
            self.steady_samples = samples;
        }
    }
}

pub trait Stt: Send + Sync {
    fn name(&self) -> String;
    fn transcribe(&self, samples: &[i16]) -> Result<String, String>;
}

/// Speech-to-text vendors offered in Settings: (vendor id, label, default model).
/// The vendor id is also the key's id in Settings > API keys.
///
/// Checked against each vendor's docs in December 2026:
/// - OpenAI: <https://developers.openai.com/api/docs/guides/speech-to-text>
///   (`gpt-transcribe` is the recommended model; `whisper-1` and the
///   `gpt-4o-*-transcribe` models are deprecated and shut down 2027-02-26).
/// - Gemini: <https://ai.google.dev/gemini-api/docs/models/gemini-3.1-flash-lite>
///   (stable, takes audio input).
/// - Groq: <https://console.groq.com/docs/speech-to-text>
/// - Cartesia: <https://docs.cartesia.ai/api-reference/stt/transcribe>
/// - NVIDIA: <https://build.nvidia.com/nvidia/parakeet-tdt-0_6b/api> (see
///   [`NVIDIA_HTTPS_MODELS`] for what is and isn't verified).
pub const STT_VENDORS: &[(&str, &str, &str)] = &[
    ("openai", "OpenAI", "gpt-transcribe"),
    ("gemini", "Google Gemini", "gemini-3.1-flash-lite"),
    ("groq", "Groq", "whisper-large-v3-turbo"),
    ("cartesia", "Cartesia", "ink-whisper"),
    ("nvidia", "NVIDIA", "parakeet-tdt-0.6b"),
];

/// Groq's OpenAI-compatible API (Bearer key, `/audio/transcriptions`).
pub const GROQ_BASE: &str = "https://api.groq.com/openai/v1";
/// Cartesia's REST API; batch speech to text is `POST {base}/stt`.
pub const CARTESIA_BASE: &str = "https://api.cartesia.ai";
/// The `Cartesia-Version` header. The docs list this as the only allowed value.
pub const CARTESIA_VERSION: &str = "2026-08-14";

/// NVIDIA hosted models (build.nvidia.com) that have a plain HTTPS
/// transcription endpoint: (model id, NVCF function id). The request goes to
/// `https://<function id>.invocation.api.nvcf.nvidia.com/v1/audio/transcriptions`
/// with `Authorization: Bearer <key>`.
///
/// Partly verified: the model's API page shows this HTTPS endpoint, but its
/// overview page says the free hosted endpoint is "not available", so the
/// call may be refused for some accounts. NVIDIA's other hosted speech
/// models (whisper-large-v3, parakeet-tdt-0.6b-v2, nemotron-asr-streaming...)
/// are gRPC only (Riva at grpc.nvcf.nvidia.com) and are not supported.
/// A self-hosted NVIDIA speech NIM works through `OPENDIVE_NVIDIA_BASE_URL`
/// (e.g. `http://localhost:9000/v1`).
pub const NVIDIA_HTTPS_MODELS: &[(&str, &str)] =
    &[("parakeet-tdt-0.6b", "2b940e91-a70e-4483-a958-d50408b96589")];

/// The key id for a speech-to-text vendor (keys are stored per vendor id).
pub fn stt_key_vendor(vendor: &str) -> &str {
    match vendor {
        "google" => "gemini",
        v => v,
    }
}

/// The name to show a person for a vendor id ("groq" -> "Groq").
pub fn stt_vendor_label(vendor: &str) -> String {
    let v = stt_key_vendor(vendor);
    match STT_VENDORS.iter().find(|(id, _, _)| *id == v) {
        Some((_, label, _)) => (*label).to_string(),
        None => match v {
            "openrouter" => "OpenRouter".into(),
            "ollama" => "Ollama".into(),
            "lmstudio" => "LM Studio".into(),
            "vllm" => "vLLM".into(),
            "openai-compatible" => "the speech server".into(),
            other => other.to_string(),
        },
    }
}

fn default_stt_model(vendor: &str) -> Option<&'static str> {
    let v = stt_key_vendor(vendor);
    STT_VENDORS
        .iter()
        .find(|(id, _, _)| *id == v)
        .map(|(_, _, m)| *m)
}

fn missing_key(label: &str) -> String {
    format!("No {label} API key. Add one in Settings > API keys.")
}

fn shorten(text: &str, max: usize) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= max {
        one_line
    } else {
        let mut s: String = one_line.chars().take(max).collect();
        s.push('…');
        s
    }
}

/// The message inside a vendor's JSON error body, if there is one.
fn error_message(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    let candidates = [
        &v["error"]["message"],
        &v["error"],
        &v["message"],
        &v["detail"],
        &v["title"],
    ];
    candidates
        .iter()
        .find_map(|c| c.as_str().filter(|s| !s.trim().is_empty()))
        .map(str::to_string)
}

/// A plain sentence for a failed request, for a person who doesn't know HTTP.
/// `status` is `None` when the service couldn't be reached at all (then
/// `body` is the network error).
pub fn describe_http_error(
    vendor_label: &str,
    status: Option<u16>,
    body: &str,
    model: &str,
) -> String {
    let body = crate::config::redact(body);
    let Some(code) = status else {
        let reason = body
            .trim()
            .trim_start_matches("network error:")
            .trim_start_matches("Network Error:")
            .trim();
        let reason = if reason.is_empty() {
            "no response".to_string()
        } else {
            shorten(reason, 120)
        };
        return format!("Couldn't reach {vendor_label}: {reason}");
    };
    let msg = error_message(&body).unwrap_or_else(|| body.trim().to_string());
    let lower = msg.to_lowercase();
    let model_unknown = lower.contains("model_not_found")
        || lower.contains("model not found")
        || (lower.contains("model")
            && (lower.contains("does not exist")
                || lower.contains("not found")
                || lower.contains("not supported")
                || lower.contains("unknown")
                || lower.contains("invalid")));
    match code {
        401 | 403 => format!("{vendor_label} rejected the API key ({code})."),
        404 => format!("{vendor_label} doesn't know the model '{model}' (404)."),
        400 | 422 if model_unknown => {
            format!("{vendor_label} doesn't know the model '{model}' ({code}).")
        }
        402 => format!("{vendor_label} says the account is out of credit (402)."),
        413 => format!("The recording was too long for {vendor_label} (413)."),
        429 => format!(
            "{vendor_label} says there were too many requests or the account is out of credit (429). Try again in a moment."
        ),
        500..=599 => {
            format!("{vendor_label} had a problem on its side ({code}). Try again in a moment.")
        }
        _ if msg.is_empty() => format!("{vendor_label} returned an error ({code})."),
        _ => format!(
            "{vendor_label} returned an error ({code}): {}",
            shorten(&msg, 160)
        ),
    }
}

/// Split an error from [`crate::http`] ("HTTP 404 from host: body" or
/// "network error: ...") into a status and the rest.
pub fn split_http_error(e: &str) -> (Option<u16>, &str) {
    match crate::http::split_status(e) {
        Some((code, body)) => (Some(code), body),
        None => (None, e),
    }
}

/// One built speech-to-text request: what [`send`] posts.
#[derive(Debug, Clone)]
pub struct SttRequest {
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

impl SttRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn boundary() -> String {
    format!(
        "opendive{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(7)
    )
}

fn multipart_request(
    url: String,
    mut headers: Vec<(&'static str, String)>,
    boundary: &str,
    fields: &[(&str, &str)],
    wav: &[u8],
) -> SttRequest {
    headers.push((
        "Content-Type",
        format!("multipart/form-data; boundary={boundary}"),
    ));
    SttRequest {
        url,
        headers,
        body: multipart(boundary, fields, "file", "speech.wav", "audio/wav", wav),
    }
}

/// OpenAI `/audio/transcriptions` and the APIs that copy it (Groq, vLLM ...).
pub fn openai_request(
    base: &str,
    model: &str,
    key: Option<&str>,
    wav: &[u8],
    boundary: &str,
) -> SttRequest {
    let mut fields = vec![("model", model)];
    // gpt-transcribe replies with JSON by default; its docs don't list a
    // `response_format` option, so don't send one. Others get "json".
    if !model.starts_with("gpt-transcribe") {
        fields.push(("response_format", "json"));
    }
    let headers = key
        .map(|k| vec![("Authorization", format!("Bearer {k}"))])
        .unwrap_or_default();
    multipart_request(
        format!("{base}/audio/transcriptions"),
        headers,
        boundary,
        &fields,
        wav,
    )
}

/// Cartesia batch speech to text: `POST {base}/stt`, Bearer key,
/// `Cartesia-Version`, form fields `file` and `model`. `language` is left at
/// Cartesia's default ("en").
pub fn cartesia_request(
    base: &str,
    model: &str,
    key: &str,
    wav: &[u8],
    boundary: &str,
) -> SttRequest {
    multipart_request(
        format!("{base}/stt"),
        vec![
            ("Authorization", format!("Bearer {key}")),
            ("Cartesia-Version", CARTESIA_VERSION.to_string()),
        ],
        boundary,
        &[("model", model)],
        wav,
    )
}

/// NVIDIA speech NIM `POST {base}/audio/transcriptions`. The NIM needs a
/// `language` or a `model`; the hosted endpoint picks the model from its
/// function id, so `model` is sent only when given (self-hosted NIM).
pub fn nvidia_request(
    base: &str,
    model: Option<&str>,
    key: Option<&str>,
    wav: &[u8],
    boundary: &str,
) -> SttRequest {
    let mut fields = vec![("language", "en-US")];
    if let Some(m) = model.filter(|m| !m.is_empty()) {
        fields.push(("model", m));
    }
    let headers = key
        .map(|k| vec![("Authorization", format!("Bearer {k}"))])
        .unwrap_or_default();
    multipart_request(
        format!("{base}/audio/transcriptions"),
        headers,
        boundary,
        &fields,
        wav,
    )
}

/// Gemini `generateContent` with the WAV inline.
pub fn gemini_request(base: &str, model: &str, key: &str, wav: &[u8]) -> SttRequest {
    let body = json!({
        "contents": [{"role": "user", "parts": [
            {"inline_data": {"mime_type": "audio/wav", "data": base64(wav)}},
            {"text": "Transcribe this speech exactly. Reply with the transcript only."}
        ]}],
        "generationConfig": {"temperature": 0}
    });
    SttRequest {
        url: format!("{base}/models/{model}:generateContent"),
        headers: vec![
            ("x-goog-api-key", key.to_string()),
            ("Content-Type", "application/json".to_string()),
        ],
        body: serde_json::to_vec(&body).unwrap_or_default(),
    }
}

/// `{"text": "..."}`: OpenAI, Groq, Cartesia (`{"type":"transcript","text":...}`)
/// and NVIDIA NIM replies.
pub fn parse_text_reply(vendor_label: &str, body: &str) -> Result<String, String> {
    let v: Value = serde_json::from_str(body)
        .map_err(|_| format!("{vendor_label} sent a reply OpenDive couldn't read."))?;
    match v["text"].as_str() {
        Some(t) => Ok(clean_transcript(t)),
        None => Err(format!("{vendor_label} sent a reply with no transcript.")),
    }
}

/// Gemini: the text parts of the first candidate.
pub fn parse_gemini_reply(body: &str) -> Result<String, String> {
    let v: Value = serde_json::from_str(body)
        .map_err(|_| "Google Gemini sent a reply OpenDive couldn't read.".to_string())?;
    let mut out = String::new();
    for p in v["candidates"][0]["content"]["parts"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(t) = p["text"].as_str() {
            out.push_str(t);
        }
    }
    Ok(clean_transcript(&out))
}

fn send(label: &str, model: &str, req: &SttRequest) -> Result<String, String> {
    post_bytes(&req.url, &req.headers, &req.body).map_err(|e| {
        let (status, rest) = split_http_error(&e);
        describe_http_error(label, status, rest, model)
    })
}

/// A base URL for a vendor `config.rs` doesn't know: env
/// `OPENDIVE_<VENDOR>_BASE_URL`, then the config's `base_urls`, then `default`.
/// The second value is true when it was overridden.
fn stt_base_url(cfg: &Config, vendor: &str, default: &str) -> Result<(String, bool), String> {
    let env = std::env::var(format!(
        "OPENDIVE_{}_BASE_URL",
        vendor.to_uppercase().replace('-', "_")
    ))
    .ok()
    .filter(|s| !s.trim().is_empty());
    let given = env.or_else(|| cfg.base_urls.get(vendor).cloned());
    let overridden = given.is_some();
    let url = given.unwrap_or_else(|| default.to_string());
    let url = url.trim().trim_end_matches('/').to_string();
    check_base_url(&url)?;
    Ok((url, overridden))
}

pub struct OpenAiStt {
    pub vendor: String,
    pub model: String,
    pub key: Option<String>,
    pub base: String,
}

/// A multipart/form-data body with one file and plain fields.
pub fn multipart(
    boundary: &str,
    fields: &[(&str, &str)],
    file_field: &str,
    filename: &str,
    mime: &str,
    data: &[u8],
) -> Vec<u8> {
    let mut b = Vec::with_capacity(data.len() + 256 + fields.len() * 96);
    for (k, v) in fields {
        b.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n")
                .as_bytes(),
        );
    }
    b.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{file_field}\"; filename=\"{filename}\"\r\nContent-Type: {mime}\r\n\r\n").as_bytes());
    b.extend_from_slice(data);
    b.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    b
}

impl Stt for OpenAiStt {
    fn name(&self) -> String {
        format!("{}:{}", self.vendor, self.model)
    }
    fn transcribe(&self, samples: &[i16]) -> Result<String, String> {
        let label = stt_vendor_label(&self.vendor);
        // Hosted services need a key; a server on this computer may not.
        if self.key.is_none() && matches!(self.vendor.as_str(), "openai" | "groq" | "openrouter") {
            return Err(missing_key(&label));
        }
        let req = openai_request(
            &self.base,
            &self.model,
            self.key.as_deref(),
            &wav(samples, RATE),
            &boundary(),
        );
        parse_text_reply(&label, &send(&label, &self.model, &req)?)
    }
}

pub struct GeminiStt {
    pub model: String,
    pub key: Option<String>,
    pub base: String,
}

impl Stt for GeminiStt {
    fn name(&self) -> String {
        format!("gemini:{}", self.model)
    }
    fn transcribe(&self, samples: &[i16]) -> Result<String, String> {
        let label = stt_vendor_label("gemini");
        let key = self.key.as_deref().ok_or_else(|| missing_key(&label))?;
        let req = gemini_request(&self.base, &self.model, key, &wav(samples, RATE));
        parse_gemini_reply(&send(&label, &self.model, &req)?)
    }
}

pub struct CartesiaStt {
    pub model: String,
    pub key: Option<String>,
    pub base: String,
}

impl Stt for CartesiaStt {
    fn name(&self) -> String {
        format!("cartesia:{}", self.model)
    }
    fn transcribe(&self, samples: &[i16]) -> Result<String, String> {
        let label = stt_vendor_label("cartesia");
        let key = self.key.as_deref().ok_or_else(|| missing_key(&label))?;
        let req = cartesia_request(
            &self.base,
            &self.model,
            key,
            &wav(samples, RATE),
            &boundary(),
        );
        parse_text_reply(&label, &send(&label, &self.model, &req)?)
    }
}

pub struct NvidiaStt {
    /// The model as named in the spec (shown to the person).
    pub model: String,
    /// The `model` form field: only for a self-hosted NIM, when one was given.
    pub send_model: Option<String>,
    pub key: Option<String>,
    pub base: String,
    /// Hosted (build.nvidia.com) needs a key; a self-hosted NIM doesn't check one.
    pub hosted: bool,
}

impl Stt for NvidiaStt {
    fn name(&self) -> String {
        format!("nvidia:{}", self.model)
    }
    fn transcribe(&self, samples: &[i16]) -> Result<String, String> {
        let label = stt_vendor_label("nvidia");
        if self.hosted && self.key.is_none() {
            return Err(missing_key(&label));
        }
        let req = nvidia_request(
            &self.base,
            self.send_model.as_deref(),
            self.key.as_deref(),
            &wav(samples, RATE),
            &boundary(),
        );
        parse_text_reply(&label, &send(&label, &self.model, &req)?)
    }
}

/// The NVCF function id for a hosted NVIDIA model: a known model id or
/// a function id given directly (`nvidia:<uuid>`).
fn nvidia_function_id(model: &str) -> Option<String> {
    let norm = model
        .trim()
        .trim_start_matches("nvidia/")
        .replace('_', ".")
        .to_lowercase();
    if let Some((_, f)) = NVIDIA_HTTPS_MODELS.iter().find(|(m, _)| *m == norm) {
        return Some((*f).to_string());
    }
    let is_uuid = model.len() == 36
        && model.chars().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        });
    is_uuid.then(|| model.to_lowercase())
}

/// Noise a recognizer writes for sounds: [music], (laughs), *cough*, ♪.
const NOISE: &str = r"\[[^\]]*\]|\([^)]*\)|（[^）]*）|［[^］]*］|【[^】]*】|\*[^*]*\*|[♪♫]+";

fn strip_noise(text: &str) -> String {
    let re = regex_lite::Regex::new(NOISE).unwrap();
    re.replace_all(text, " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Clean a transcript before it runs: drop noise tags and extra spaces, but
/// keep a quoted dictation after "type" as said (`type "Call (212) 555-0147"`)
/// when it ends the request.
pub fn clean_transcript(text: &str) -> String {
    let lower = text.to_lowercase();
    let pairs = [('"', '"'), ('\'', '\''), ('“', '”'), ('‘', '’')];
    let mut from = 0;
    while let Some(i) = lower[from..].find("type").map(|i| i + from) {
        from = i + 4;
        let word_start = i == 0
            || !lower[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric());
        let after = &text[i + 4..];
        let open_at = after.len() - after.trim_start().len();
        if !word_start || open_at == 0 {
            continue;
        }
        let Some(open) = after[open_at..].chars().next() else {
            continue;
        };
        let Some(&(_, close)) = pairs.iter().find(|(o, _)| *o == open) else {
            continue;
        };
        let body_start = i + 4 + open_at + open.len_utf8();
        // The first closing quote after which only noise, punctuation and "please" remain.
        for (j, c) in text[body_start..].char_indices() {
            if c != close {
                continue;
            }
            let end = body_start + j + c.len_utf8();
            let rest = strip_noise(&text[end..]).to_lowercase();
            let rest: String = rest
                .replace("please", " ")
                .chars()
                .filter(|c| !matches!(c, '.' | ',' | '!' | '?') && !c.is_whitespace())
                .collect();
            if rest.is_empty() {
                let head = strip_noise(&text[..i]);
                let quoted = &text[i + 4 + open_at..end];
                return if head.is_empty() {
                    format!("type {quoted}")
                } else {
                    format!("{head} type {quoted}")
                };
            }
        }
    }
    strip_noise(text)
}

pub struct FakeStt(pub String);

impl Stt for FakeStt {
    fn name(&self) -> String {
        "fake".into()
    }
    fn transcribe(&self, _: &[i16]) -> Result<String, String> {
        Ok(self.0.clone())
    }
}

pub fn get_stt(spec: &str, cfg: &Config) -> Result<Box<dyn Stt>, String> {
    let (vendor, model) = split_spec(spec);
    let model_or_default = |m: String| {
        if m.is_empty() {
            default_stt_model(&vendor).unwrap_or_default().to_string()
        } else {
            m
        }
    };
    match vendor.as_str() {
        "fake" => Ok(Box::new(FakeStt(model))),
        "gemini" | "google" => Ok(Box::new(GeminiStt {
            model: model_or_default(model),
            key: cfg.api_key(stt_key_vendor(&vendor)),
            base: cfg.base_url("gemini")?,
        })),
        "groq" => Ok(Box::new(OpenAiStt {
            model: model_or_default(model),
            key: cfg.api_key("groq"),
            base: stt_base_url(cfg, "groq", GROQ_BASE)?.0,
            vendor,
        })),
        "cartesia" => Ok(Box::new(CartesiaStt {
            model: model_or_default(model),
            key: cfg.api_key("cartesia"),
            base: stt_base_url(cfg, "cartesia", CARTESIA_BASE)?.0,
        })),
        "nvidia" => {
            let given = (!model.is_empty()).then(|| model.clone());
            let model = model_or_default(model);
            // A self-hosted speech NIM: OPENDIVE_NVIDIA_BASE_URL (or base_urls) set.
            let (base, overridden) = stt_base_url(cfg, "nvidia", "https://unused.invalid")?;
            if overridden {
                return Ok(Box::new(NvidiaStt {
                    model,
                    send_model: given,
                    key: cfg.api_key("nvidia"),
                    base,
                    hosted: false,
                }));
            }
            let Some(fid) = nvidia_function_id(&model) else {
                return Err(format!(
                    "NVIDIA's hosted speech model '{model}' only works over gRPC, which OpenDive doesn't support yet. Use nvidia:parakeet-tdt-0.6b or another speech vendor."
                ));
            };
            Ok(Box::new(NvidiaStt {
                model,
                send_model: None,
                key: cfg.api_key("nvidia"),
                base: format!("https://{fid}.invocation.api.nvcf.nvidia.com/v1"),
                hosted: true,
            }))
        }
        "openai" => Ok(Box::new(OpenAiStt {
            model: model_or_default(model),
            key: cfg.api_key("openai"),
            base: cfg.base_url("openai")?,
            vendor,
        })),
        _ => Ok(Box::new(OpenAiStt {
            key: cfg.api_key(&vendor),
            base: cfg.base_url(&vendor)?,
            vendor,
            model,
        })),
    }
}

#[cfg(test)]
mod clean_tests {
    use super::clean_transcript;

    #[test]
    fn cleans_noise_and_keeps_dictation() {
        assert_eq!(
            clean_transcript("  [music] open notepad (coughs) ♪ "),
            "open notepad"
        );
        assert_eq!(
            clean_transcript("*laughs* scroll   down 【noise】"),
            "scroll down"
        );
        assert_eq!(
            clean_transcript("[silence] type \"Call (212) 555-0147\" [music]."),
            "type \"Call (212) 555-0147\""
        );
        assert_eq!(
            clean_transcript("type “it's [really] fine” please"),
            "type “it's [really] fine”"
        );
        // Not at the end of the request: cleaned like the rest.
        assert_eq!(
            clean_transcript("type \"a (b)\" and press enter"),
            "type \"a \" and press enter"
        );
        assert_eq!(clean_transcript("prototype \"x (y)\""), "prototype \"x \"");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_header() {
        let w = wav(&[0, 1, -1], 16000);
        assert_eq!(&w[..4], b"RIFF");
        assert_eq!(w.len(), 44 + 6);
        assert_eq!(u32::from_le_bytes(w[40..44].try_into().unwrap()), 6);
    }

    #[test]
    fn vad_finds_an_utterance() {
        let mut v = EnergyVad::new(300);
        let quiet = vec![10i16; 320];
        let loud: Vec<i16> = (0..320)
            .map(|i| if i % 2 == 0 { 8000 } else { -8000 })
            .collect();
        let mut events = Vec::new();
        for _ in 0..20 {
            events.extend(v.feed(&quiet));
        }
        for _ in 0..30 {
            events.extend(v.feed(&loud));
        }
        for _ in 0..30 {
            events.extend(v.feed(&quiet));
        }
        assert_eq!(events.first(), Some(&VadEvent::Start));
        match events.last() {
            Some(VadEvent::End(pcm)) => assert!(pcm.len() >= 30 * 320),
            other => panic!("{other:?}"),
        }
    }

    /// Alternating PCM16 at a fixed amplitude. RMS equals `level`.
    fn pcm16(level: i16, n: usize) -> Vec<i16> {
        (0..n)
            .map(|i| if i % 2 == 0 { level } else { -level })
            .collect()
    }

    #[test]
    fn steady_hum_ends_without_silence() {
        // Hangover is long and no silence is fed, so only the escape can close.
        let mut v = EnergyVad::new(2_000);
        let loud = pcm16(8_000, 160);
        let hum = pcm16(1_600, 160); // about 14 dB under the burst, one level
        let mut events = Vec::new();
        for _ in 0..20 {
            events.extend(v.feed(&loud));
        }
        assert_eq!(events.first(), Some(&VadEvent::Start));
        for _ in 0..74 {
            events.extend(v.feed(&hum));
        }
        assert_eq!(events.last(), Some(&VadEvent::Start));
        events.extend(v.feed(&hum)); // 75 * 160 samples = 750 ms
        match events.last() {
            Some(VadEvent::End(pcm)) => {
                assert_eq!(pcm.iter().filter(|s| s.abs() == 8_000).count(), 20 * 160);
                assert_eq!(pcm.iter().filter(|s| s.abs() == 1_600).count(), 75 * 160);
            }
            _ => panic!("steady hum should end the utterance"),
        }
        assert!(!v.active());
    }

    #[test]
    fn varying_speech_does_not_trip_the_escape() {
        let mut v = EnergyVad::new(500);
        let loud = pcm16(8_000, 160);
        let soft = pcm16(1_600, 160);
        let softer = pcm16(400, 160); // more than 6 dB under `soft`
        let quiet = pcm16(10, 160);
        let mut events = Vec::new();
        for _ in 0..20 {
            events.extend(v.feed(&loud));
        }
        assert_eq!(events.first(), Some(&VadEvent::Start));
        // Longer than the 750 ms escape, rising and falling like syllables.
        for _ in 0..80 {
            events.extend(v.feed(&soft));
            events.extend(v.feed(&softer));
        }
        assert_eq!(events.last(), Some(&VadEvent::Start));
        assert!(v.active());
        for _ in 0..49 {
            events.extend(v.feed(&quiet));
        }
        assert!(v.active());
        events.extend(v.feed(&quiet)); // 50 * 160 samples = 500 ms of silence
        match events.last() {
            Some(VadEvent::End(_)) => {}
            _ => panic!("silence hangover should end the utterance"),
        }
        assert!(!v.active());
    }

    /// Feed `pcm` in `chunk`-sample pieces; the sample index of each event.
    fn boundaries(v: &mut EnergyVad, pcm: &[i16], chunk: usize) -> Vec<(&'static str, usize)> {
        let mut out = Vec::new();
        for (i, c) in pcm.chunks(chunk).enumerate() {
            for e in v.feed(c) {
                let kind = match e {
                    VadEvent::Start => "start",
                    VadEvent::End(_) => "end",
                };
                out.push((kind, (i + 1) * chunk));
            }
        }
        out
    }

    #[test]
    fn quiet_syllables_dipping_below_the_gate_stay_in_one_request() {
        // Only the tops of these syllables clear the gate. Counting just those
        // peaks as a steady sound used to end the request halfway through
        // (upstream PR 773). 160 samples = 10 ms.
        let mut pcm = pcm16(8_000, 160 * 50); // a word, 500 ms
        for _ in 0..30 {
            pcm.extend(pcm16(1_000, 160 * 4)); // a quiet syllable's top, 40 ms
            pcm.extend(pcm16(60, 160 * 6)); // the dip between syllables, 60 ms
        }
        pcm.extend(pcm16(10, 160 * 150));
        let mut v = EnergyVad::new(1_000);
        v.noise_db = -70.0;
        let events = boundaries(&mut v, &pcm, 160);
        let kinds: Vec<&str> = events.iter().map(|e| e.0).collect();
        assert_eq!(kinds, ["start", "end"], "{events:?}");
        // The 1 s hangover after the last syllable's top ends it, not the
        // noise escape (which would have closed it after 19 syllables).
        assert_eq!(events[1].1, 160 * (50 + 29 * 10 + 4 + 100), "{events:?}");
    }

    #[test]
    fn a_short_dip_under_the_gate_keeps_the_noise_timer() {
        // A hum that dips just under the gate for 20 ms: the dip neither
        // counts toward the 750 ms of noise nor restarts it.
        let mut pcm = pcm16(8_000, 160 * 30);
        pcm.extend(pcm16(1_600, 160 * 30));
        pcm.extend(pcm16(60, 160 * 2));
        pcm.extend(pcm16(1_600, 160 * 60));
        let mut v = EnergyVad::new(2_000);
        v.noise_db = -70.0;
        let events = boundaries(&mut v, &pcm, 160);
        // 300 ms + 450 ms of hum = 750 ms, the 20 ms dip not counted.
        assert_eq!(events.last(), Some(&("end", 160 * (30 + 30 + 2 + 45))));
        // A 40 ms dip restarts the count: 750 ms of hum after it.
        let mut pcm = pcm16(8_000, 160 * 30);
        pcm.extend(pcm16(1_600, 160 * 30));
        pcm.extend(pcm16(60, 160 * 4));
        pcm.extend(pcm16(1_600, 160 * 80));
        let mut v = EnergyVad::new(2_000);
        v.noise_db = -70.0;
        let events = boundaries(&mut v, &pcm, 160);
        assert_eq!(events.last(), Some(&("end", 160 * (30 + 30 + 4 + 75))));
    }

    #[test]
    fn noise_escape_off_holds_the_hum() {
        let mut v = EnergyVad::new(2_000);
        v.noise_escape_ms = 0;
        let loud = pcm16(8_000, 160);
        let hum = pcm16(1_600, 160);
        let mut events = Vec::new();
        for _ in 0..20 {
            events.extend(v.feed(&loud));
        }
        for _ in 0..100 {
            events.extend(v.feed(&hum));
        }
        assert_eq!(events.first(), Some(&VadEvent::Start));
        assert_eq!(events.last(), Some(&VadEvent::Start));
        assert!(v.active());
    }

    #[test]
    fn multipart_shape() {
        let b = multipart("B", &[("model", "m")], "file", "a.wav", "audio/wav", b"xy");
        let s = String::from_utf8_lossy(&b);
        assert!(
            s.starts_with("--B\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nm\r\n")
        );
        assert!(s.ends_with("xy\r\n--B--\r\n"));
    }
}

#[cfg(test)]
mod vendor_tests {
    use super::*;

    fn body_str(r: &SttRequest) -> String {
        String::from_utf8_lossy(&r.body).into_owned()
    }

    fn has_field(r: &SttRequest, name: &str, value: &str) -> bool {
        body_str(r).contains(&format!(
            "Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        ))
    }

    #[test]
    fn openai_and_groq_requests() {
        let r = openai_request(GROQ_BASE, "whisper-large-v3-turbo", Some("k1"), b"WAV", "B");
        assert_eq!(r.url, "https://api.groq.com/openai/v1/audio/transcriptions");
        assert_eq!(r.header("authorization"), Some("Bearer k1"));
        assert_eq!(
            r.header("Content-Type"),
            Some("multipart/form-data; boundary=B")
        );
        assert!(has_field(&r, "model", "whisper-large-v3-turbo"));
        assert!(has_field(&r, "response_format", "json"));
        assert!(body_str(&r).contains("name=\"file\"; filename=\"speech.wav\""));
        assert!(body_str(&r).contains("Content-Type: audio/wav\r\n\r\nWAV\r\n--B--"));

        let r = openai_request(
            "https://api.openai.com/v1",
            "gpt-transcribe",
            Some("k"),
            b"W",
            "B",
        );
        assert_eq!(r.url, "https://api.openai.com/v1/audio/transcriptions");
        assert!(has_field(&r, "model", "gpt-transcribe"));
        assert!(!body_str(&r).contains("response_format"));

        // A local server with no key sends no Authorization header.
        let r = openai_request("http://localhost:8000/v1", "m", None, b"W", "B");
        assert_eq!(r.header("Authorization"), None);
    }

    #[test]
    fn cartesia_request_shape() {
        let r = cartesia_request(CARTESIA_BASE, "ink-whisper", "ck", b"WAV", "B");
        assert_eq!(r.url, "https://api.cartesia.ai/stt");
        assert_eq!(r.header("Authorization"), Some("Bearer ck"));
        assert_eq!(r.header("Cartesia-Version"), Some(CARTESIA_VERSION));
        assert!(
            r.header("Content-Type")
                .unwrap()
                .starts_with("multipart/form-data")
        );
        assert!(has_field(&r, "model", "ink-whisper"));
        assert!(body_str(&r).contains("name=\"file\"; filename=\"speech.wav\""));
    }

    #[test]
    fn nvidia_request_shape() {
        let base = "https://2b940e91-a70e-4483-a958-d50408b96589.invocation.api.nvcf.nvidia.com/v1";
        let r = nvidia_request(base, None, Some("nk"), b"WAV", "B");
        assert_eq!(
            r.url,
            "https://2b940e91-a70e-4483-a958-d50408b96589.invocation.api.nvcf.nvidia.com/v1/audio/transcriptions"
        );
        assert_eq!(r.header("Authorization"), Some("Bearer nk"));
        assert!(has_field(&r, "language", "en-US"));
        assert!(!body_str(&r).contains("name=\"model\""));
        let r = nvidia_request("http://localhost:9000/v1", Some("my-asr"), None, b"W", "B");
        assert!(has_field(&r, "model", "my-asr"));
        assert_eq!(r.header("Authorization"), None);
    }

    #[test]
    fn gemini_request_shape() {
        let r = gemini_request(
            "https://generativelanguage.googleapis.com/v1beta",
            "gemini-3.1-flash-lite",
            "gk",
            b"WAV",
        );
        assert_eq!(
            r.url,
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-3.1-flash-lite:generateContent"
        );
        assert_eq!(r.header("x-goog-api-key"), Some("gk"));
        assert_eq!(r.header("Content-Type"), Some("application/json"));
        let v: Value = serde_json::from_slice(&r.body).unwrap();
        let part = &v["contents"][0]["parts"][0]["inline_data"];
        assert_eq!(part["mime_type"], "audio/wav");
        assert_eq!(part["data"], base64(b"WAV"));
    }

    #[test]
    fn parses_replies() {
        // OpenAI / Groq.
        assert_eq!(
            parse_text_reply(
                "Groq",
                r#"{"text":" open notepad ","x_groq":{"id":"req_1"}}"#
            ),
            Ok("open notepad".to_string())
        );
        // Cartesia.
        assert_eq!(
            parse_text_reply(
                "Cartesia",
                r#"{"type":"transcript","request_id":"r","text":"scroll down","language":"en","duration":1.2}"#
            ),
            Ok("scroll down".to_string())
        );
        // NVIDIA NIM.
        assert_eq!(
            parse_text_reply(
                "NVIDIA",
                r#"{"text":"[music] hello","usage":{"type":"duration","seconds":1.0}}"#
            ),
            Ok("hello".to_string())
        );
        assert!(
            parse_text_reply("Groq", "not json")
                .unwrap_err()
                .contains("Groq")
        );
        assert!(
            parse_text_reply("Groq", "{}")
                .unwrap_err()
                .contains("no transcript")
        );
        // Gemini.
        assert_eq!(
            parse_gemini_reply(
                r#"{"candidates":[{"content":{"parts":[{"text":"open "},{"text":"mail"}]}}]}"#
            ),
            Ok("open mail".to_string())
        );
        assert_eq!(parse_gemini_reply("{}"), Ok(String::new()));
    }

    #[test]
    fn describes_errors() {
        let d = describe_http_error;
        assert_eq!(
            d(
                "Groq",
                Some(401),
                r#"{"error":{"message":"Invalid API Key"}}"#,
                "m"
            ),
            "Groq rejected the API key (401)."
        );
        assert_eq!(
            d("Cartesia", Some(403), "", "m"),
            "Cartesia rejected the API key (403)."
        );
        assert_eq!(
            d("Groq", Some(404), "", "whisper-x"),
            "Groq doesn't know the model 'whisper-x' (404)."
        );
        assert_eq!(
            d(
                "OpenAI",
                Some(400),
                r#"{"error":{"message":"The model `gpt-x` does not exist","code":"model_not_found"}}"#,
                "gpt-x"
            ),
            "OpenAI doesn't know the model 'gpt-x' (400)."
        );
        assert_eq!(
            d(
                "Groq",
                None,
                "network error: Dns Failed: resolve dns name 'api.groq.com:443'",
                "m"
            ),
            "Couldn't reach Groq: Dns Failed: resolve dns name 'api.groq.com:443'"
        );
        assert_eq!(d("Groq", None, "", "m"), "Couldn't reach Groq: no response");
        assert!(d("Groq", Some(429), "", "m").contains("(429)"));
        assert!(d("NVIDIA", Some(503), "", "m").contains("problem on its side (503)"));
        assert_eq!(
            d(
                "Cartesia",
                Some(400),
                r#"{"message":"file is empty"}"#,
                "ink-whisper"
            ),
            "Cartesia returned an error (400): file is empty"
        );
        // Keys never show in a message.
        assert!(!d("OpenAI", Some(400), "bad key sk-abcdefghijklmnop1234", "m").contains("sk-abc"));
        let long = "x".repeat(500);
        assert!(d("Groq", None, &long, "m").chars().count() < 160);
    }

    #[test]
    fn splits_http_errors() {
        assert_eq!(split_http_error("HTTP 404: nope"), (Some(404), "nope"));
        assert_eq!(
            split_http_error("HTTP 401 from api.groq.com: {\"error\":{}}"),
            (Some(401), "{\"error\":{}}")
        );
        assert_eq!(split_http_error("HTTP 500:"), (Some(500), ""));
        assert_eq!(
            split_http_error("network error: timed out"),
            (None, "network error: timed out")
        );
    }

    #[test]
    fn get_stt_vendors_and_defaults() {
        let cfg = Config::default();
        let name = |spec: &str| get_stt(spec, &cfg).map(|s| s.name());
        assert_eq!(name("openai:"), Ok("openai:gpt-transcribe".into()));
        assert_eq!(name("openai:whisper-1"), Ok("openai:whisper-1".into()));
        assert_eq!(name("gemini"), Ok("gemini:gemini-3.1-flash-lite".into()));
        assert_eq!(name("google:"), Ok("gemini:gemini-3.1-flash-lite".into()));
        assert_eq!(name("groq:"), Ok("groq:whisper-large-v3-turbo".into()));
        assert_eq!(
            name("groq:whisper-large-v3"),
            Ok("groq:whisper-large-v3".into())
        );
        assert_eq!(name("cartesia:"), Ok("cartesia:ink-whisper".into()));
        assert_eq!(
            name("Cartesia:ink-whisper"),
            Ok("cartesia:ink-whisper".into())
        );
        assert_eq!(name("nvidia:"), Ok("nvidia:parakeet-tdt-0.6b".into()));
        assert_eq!(
            name("nvidia:nvidia/parakeet-tdt-0_6b"),
            Ok("nvidia:nvidia/parakeet-tdt-0_6b".into())
        );
        let e = name("nvidia:whisper-large-v3").unwrap_err();
        assert!(e.contains("gRPC"), "{e}");
        assert_eq!(name("fake:hi"), Ok("fake".into()));
        // Every listed vendor builds with an empty model.
        for (id, _, default) in STT_VENDORS {
            assert_eq!(name(&format!("{id}:")), Ok(format!("{id}:{default}")));
        }
    }

    #[test]
    fn nvidia_function_ids() {
        let fid = "2b940e91-a70e-4483-a958-d50408b96589";
        assert_eq!(
            nvidia_function_id("parakeet-tdt-0.6b").as_deref(),
            Some(fid)
        );
        assert_eq!(
            nvidia_function_id("nvidia/parakeet-tdt-0_6b").as_deref(),
            Some(fid)
        );
        assert_eq!(
            nvidia_function_id(&fid.to_uppercase()).as_deref(),
            Some(fid)
        );
        assert_eq!(nvidia_function_id("parakeet-tdt-0.6b-v2"), None);
        assert_eq!(nvidia_function_id("not-a-uuid"), None);
    }

    #[test]
    fn missing_keys_say_where_to_add_them() {
        let samples = [0i16; 160];
        let groq = OpenAiStt {
            vendor: "groq".into(),
            model: "whisper-large-v3-turbo".into(),
            key: None,
            base: GROQ_BASE.into(),
        };
        assert_eq!(
            groq.transcribe(&samples),
            Err("No Groq API key. Add one in Settings > API keys.".into())
        );
        let c = CartesiaStt {
            model: "ink-whisper".into(),
            key: None,
            base: CARTESIA_BASE.into(),
        };
        assert_eq!(
            c.transcribe(&samples),
            Err("No Cartesia API key. Add one in Settings > API keys.".into())
        );
        let n = NvidiaStt {
            model: "parakeet-tdt-0.6b".into(),
            send_model: None,
            key: None,
            base: "https://x.invalid/v1".into(),
            hosted: true,
        };
        assert_eq!(
            n.transcribe(&samples),
            Err("No NVIDIA API key. Add one in Settings > API keys.".into())
        );
        let g = GeminiStt {
            model: "gemini-3.1-flash-lite".into(),
            key: None,
            base: "https://x.invalid".into(),
        };
        assert_eq!(
            g.transcribe(&samples),
            Err("No Google Gemini API key. Add one in Settings > API keys.".into())
        );
    }

    #[test]
    fn vendor_labels_and_keys() {
        assert_eq!(stt_vendor_label("groq"), "Groq");
        assert_eq!(stt_vendor_label("google"), "Google Gemini");
        assert_eq!(stt_vendor_label("vllm"), "vLLM");
        assert_eq!(stt_key_vendor("google"), "gemini");
        assert_eq!(stt_key_vendor("nvidia"), "nvidia");
    }
}
