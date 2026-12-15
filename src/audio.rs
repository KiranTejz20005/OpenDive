//! Voice: WAV encoding, an energy voice detector, and speech to text.
//!
//! STT backends (one `vendor:model` string):
//! - `openai:<model>` and any OpenAI-compatible `/audio/transcriptions`
//!   (`groq:`, `openai-compatible:`, `vllm:` ...)
//! - `gemini:<model>` generateContent with inline WAV
//! - `fake:<text>` returns the text (tests)

use serde_json::{Value, json};

use crate::config::{Config, split_spec};
use crate::http::{post_bytes, post_json};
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
pub struct EnergyVad {
    pub rate: u32,
    pub margin_db: f64,
    pub min_db: f64,
    pub start_ms: u32,
    pub hangover_ms: u32,
    pub max_utterance_s: f64,
    pub noise_db: f64,
    voiced: u64,
    silent: u64,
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
            max_utterance_s: 20.0,
            noise_db: -60.0,
            voiced: 0,
            silent: 0,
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
            if self.voiced * 1000 >= self.start_ms as u64 * self.rate as u64 {
                self.active = true;
                self.silent = 0;
                self.buf = self.pre.concat();
                out.push(VadEvent::Start);
            }
            return out;
        }
        self.buf.extend_from_slice(pcm);
        self.silent = if voiced { 0 } else { self.silent + n };
        if self.silent * 1000 >= self.hangover_ms as u64 * self.rate as u64
            || self.buf.len() as f64 / self.rate as f64 >= self.max_utterance_s
        {
            out.push(VadEvent::End(std::mem::take(&mut self.buf)));
            self.active = false;
            self.voiced = 0;
            self.pre.clear();
        }
        out
    }
}

pub trait Stt: Send + Sync {
    fn name(&self) -> String;
    fn transcribe(&self, samples: &[i16]) -> Result<String, String>;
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
    let mut b = Vec::new();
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
        let boundary = format!(
            "opendive{:x}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(7)
        );
        let body = multipart(
            &boundary,
            &[("model", &self.model), ("response_format", "json")],
            "file",
            "speech.wav",
            "audio/wav",
            &wav(samples, RATE),
        );
        let mut headers = vec![(
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        )];
        match &self.key {
            Some(k) => headers.push(("Authorization", format!("Bearer {k}"))),
            None if self.vendor == "openai" => {
                return Err("no OpenAI API key for speech to text: add it in Settings".into());
            }
            None => {}
        }
        let text = post_bytes(
            &format!("{}/audio/transcriptions", self.base),
            &headers,
            &body,
        )
        .map_err(|e| format!("speech to text: {e}"))?;
        let v: Value =
            serde_json::from_str(&text).map_err(|_| "speech to text: bad reply".to_string())?;
        Ok(clean_transcript(v["text"].as_str().unwrap_or("")))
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
        let key = self
            .key
            .clone()
            .ok_or("no Gemini API key for speech to text")?;
        let body = json!({
            "contents": [{"role": "user", "parts": [
                {"inline_data": {"mime_type": "audio/wav", "data": base64(&wav(samples, RATE))}},
                {"text": "Transcribe this speech exactly. Reply with the transcript only."}
            ]}],
            "generationConfig": {"temperature": 0}
        });
        let v = post_json(
            &format!("{}/models/{}:generateContent", self.base, self.model),
            &[("x-goog-api-key", key)],
            &body,
        )
        .map_err(|e| format!("speech to text: {e}"))?;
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
    match vendor.as_str() {
        "fake" => Ok(Box::new(FakeStt(model))),
        "gemini" | "google" => Ok(Box::new(GeminiStt {
            model: if model.is_empty() {
                "gemini-3.1-flash-lite".into()
            } else {
                model
            },
            key: cfg.api_key("gemini"),
            base: cfg.base_url("gemini")?,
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
