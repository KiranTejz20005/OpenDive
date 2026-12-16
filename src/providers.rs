//! Model providers: one `vendor:model` string picks the planner.
//!
//! - `openai:<model>` OpenAI Responses API
//! - `anthropic:<model>` (`claude:`) Anthropic Messages API
//! - `gemini:<model>` (`google:`) Gemini streamGenerateContent; writes a 0-1000 grid
//! - `openrouter:<model>` OpenRouter (OpenAI-compatible)
//! - `ollama:`, `lmstudio:`, `vllm:`, `openai-compatible:` any /v1/chat/completions server
//! - `fake:demo` a scripted model for the demo and tests (no key, no network)
//!
//! Every adapter streams text deltas as they arrive so the brain can run each
//! command line the moment it is complete.

use std::sync::Mutex;
use std::time::Instant;

use serde_json::{Value, json};

use crate::commands::Space;
use crate::config::{Config, redact, split_spec};
use crate::http::{post_json_stream, sse};
use crate::image::Frame;

#[derive(Debug, Clone)]
pub struct Message {
    pub role: String,
    pub content: String,
}

impl Message {
    pub fn system(c: impl Into<String>) -> Self {
        Message {
            role: "system".into(),
            content: c.into(),
        }
    }
    pub fn user(c: impl Into<String>) -> Self {
        Message {
            role: "user".into(),
            content: c.into(),
        }
    }
}

/// Wall-clock marks for one streamed request, in ms since it started.
#[derive(Debug, Clone, Default)]
pub struct Timing {
    pub headers_ms: Option<f64>,
    pub first_token_ms: Option<f64>,
    pub total_ms: f64,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

struct Clock {
    start: Instant,
    t: Timing,
}

impl Clock {
    fn new() -> Self {
        Clock {
            start: Instant::now(),
            t: Timing::default(),
        }
    }
    fn ms(&self) -> f64 {
        self.start.elapsed().as_secs_f64() * 1000.0
    }
    fn headers(&mut self) {
        self.t
            .headers_ms
            .get_or_insert(self.start.elapsed().as_secs_f64() * 1000.0);
    }
    fn token(&mut self) {
        if self.t.first_token_ms.is_none() {
            self.t.first_token_ms = Some(self.ms());
        }
    }
    fn done(mut self) -> Timing {
        self.t.total_ms = self.ms();
        self.t
    }
}

pub type OnText<'a> = dyn FnMut(&str) -> bool + 'a;

pub trait Provider: Send + Sync {
    fn name(&self) -> String;
    /// How the model writes X Y.
    fn space(&self) -> Space {
        Space::Pixels
    }
    /// Stream text deltas to `on_text`; it returns false to stop the stream.
    fn stream(
        &self,
        messages: &[Message],
        images: &[Frame],
        max_tokens: u32,
        on_text: &mut OnText,
    ) -> Result<Timing, String>;

    /// The whole reply as one string.
    fn complete(
        &self,
        messages: &[Message],
        images: &[Frame],
        max_tokens: u32,
    ) -> Result<String, String> {
        let mut out = String::new();
        self.stream(messages, images, max_tokens, &mut |t| {
            out.push_str(t);
            true
        })?;
        Ok(out)
    }
}

pub fn get_provider(spec: &str, cfg: &Config) -> Result<Box<dyn Provider>, String> {
    let (vendor, model) = split_spec(spec);
    if model.is_empty() && vendor != "fake" {
        return Err(format!(
            "provider {spec:?} needs a model, e.g. {vendor}:<model>"
        ));
    }
    Ok(match vendor.as_str() {
        "openai" | "openai-responses" => Box::new(OpenAI {
            model,
            key: cfg.api_key("openai"),
            base: cfg.base_url("openai")?,
        }),
        "anthropic" | "claude" => Box::new(Anthropic {
            model,
            key: cfg.api_key("anthropic"),
            base: cfg.base_url("anthropic")?,
        }),
        "gemini" | "google" => Box::new(Gemini {
            model: model.trim_start_matches("models/").to_string(),
            key: cfg.api_key("gemini"),
            base: cfg.base_url("gemini")?,
            thinking: Mutex::new(Gemini::default_thinking(&model)),
        }),
        "openrouter" | "ollama" | "lmstudio" | "vllm" | "openai-compatible" => {
            Box::new(Compatible {
                key: cfg.api_key(&vendor),
                base: cfg.base_url(&vendor)?,
                space: Space::by_model(&model),
                model,
                vendor,
                reasoning_effort: cfg.reasoning_effort.clone(),
            })
        }
        // fake:script:PATH plays turns from a file, separated by lines of "---".
        "fake" if model.starts_with("script:") => {
            Box::new(Fake::from_file(&model["script:".len()..])?)
        }
        "fake" => Box::new(Fake::demo()),
        _ => {
            return Err(format!(
                "unknown provider {vendor:?}; use openai, anthropic, gemini, openrouter, ollama, lmstudio, vllm, openai-compatible or fake"
            ));
        }
    })
}

/// Resolve `auto` against the provider.
pub fn coordinate_space(p: &dyn Provider, setting: &str) -> Space {
    match setting {
        "pixels" => Space::Pixels,
        "norm1000" => Space::Norm1000,
        _ => p.space(),
    }
}

fn need_key(key: &Option<String>, vendor: &str, env: &str) -> Result<String, String> {
    key.clone().ok_or_else(|| {
        format!(
            "No {vendor} API key. Add one in Settings > API keys from the tray menu, or set {env}."
        )
    })
}

// ---------------------------------------------------------------- OpenAI

pub struct OpenAI {
    pub model: String,
    pub key: Option<String>,
    pub base: String,
}

impl OpenAI {
    pub fn payload(&self, messages: &[Message], images: &[Frame], max_tokens: u32) -> Value {
        let mut items: Vec<Value> = messages
            .iter()
            .map(|m| json!({"role": m.role, "content": m.content}))
            .collect();
        if !images.is_empty() {
            if items.last().is_none_or(|m| m["role"] != "user") {
                items.push(json!({"role": "user", "content": ""}));
            }
            let last = items.last_mut().unwrap();
            let text = last["content"].as_str().unwrap_or("").to_string();
            let mut parts = Vec::new();
            if !text.is_empty() {
                parts.push(json!({"type": "input_text", "text": text}));
            }
            for f in images {
                parts.push(json!({"type": "input_image", "image_url": f.data_url()}));
            }
            last["content"] = Value::Array(parts);
        }
        json!({"model": self.model, "input": items, "stream": true, "store": false, "max_output_tokens": max_tokens})
    }
}

impl Provider for OpenAI {
    fn name(&self) -> String {
        format!("openai:{}", self.model)
    }
    fn stream(
        &self,
        messages: &[Message],
        images: &[Frame],
        max_tokens: u32,
        on_text: &mut OnText,
    ) -> Result<Timing, String> {
        let key = need_key(&self.key, "OpenAI", "OPENAI_API_KEY")?;
        let mut clock = Clock::new();
        let mut r = post_json_stream(
            &format!("{}/responses", self.base),
            &[("Authorization", format!("Bearer {key}"))],
            &self.payload(messages, images, max_tokens),
        )
        .map_err(|e| plain_error("OpenAI", &self.model, &e))?;
        clock.headers();
        let mut finished = false;
        sse(&mut *r, &mut |d| {
            if d == "[DONE]" {
                finished = true;
                return Ok(false);
            }
            let ev: Value =
                serde_json::from_str(d).map_err(|e| format!("OpenAI: bad event: {e}"))?;
            match ev["type"].as_str().unwrap_or("") {
                "response.output_text.delta" => {
                    if let Some(t) = ev["delta"].as_str() {
                        clock.token();
                        if !on_text(t) {
                            finished = true;
                            return Ok(false);
                        }
                    }
                }
                "response.completed" => {
                    let u = &ev["response"]["usage"];
                    clock.t.input_tokens = u["input_tokens"].as_u64();
                    clock.t.output_tokens = u["output_tokens"].as_u64();
                    finished = true;
                    return Ok(false);
                }
                k @ ("error"
                | "response.failed"
                | "response.incomplete"
                | "response.refusal.done") => {
                    let msg = ev["error"]["message"]
                        .as_str()
                        .or(ev["response"]["error"]["message"].as_str())
                        .unwrap_or("");
                    return Err(redact(&format!("OpenAI: {k} {msg}")));
                }
                _ => {}
            }
            Ok(true)
        })?;
        if !finished {
            return Err("OpenAI: stream ended early".into());
        }
        Ok(clock.done())
    }
}

// ------------------------------------------------------------- Anthropic

pub struct Anthropic {
    pub model: String,
    pub key: Option<String>,
    pub base: String,
}

impl Anthropic {
    pub fn payload(&self, messages: &[Message], images: &[Frame], max_tokens: u32) -> Value {
        let system: Vec<&str> = messages
            .iter()
            .filter(|m| m.role == "system")
            .map(|m| m.content.as_str())
            .collect();
        let mut convo: Vec<Value> = messages
            .iter()
            .filter(|m| m.role != "system")
            .map(|m| json!({"role": m.role, "content": [{"type": "text", "text": m.content}]}))
            .collect();
        if !images.is_empty() {
            if convo.last().is_none_or(|m| m["role"] != "user") {
                convo.push(json!({"role": "user", "content": []}));
            }
            let last = convo.last_mut().unwrap();
            let mut blocks: Vec<Value> = images
                .iter()
                .map(|f| json!({"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": f.b64()}}))
                .collect();
            blocks.extend(last["content"].as_array().cloned().unwrap_or_default());
            last["content"] = Value::Array(blocks);
        }
        let mut p = json!({"model": self.model, "max_tokens": max_tokens, "messages": convo, "stream": true});
        if !system.is_empty() {
            p["system"] = json!(system.join("\n\n"));
        }
        p
    }
}

impl Provider for Anthropic {
    fn name(&self) -> String {
        format!("anthropic:{}", self.model)
    }
    fn stream(
        &self,
        messages: &[Message],
        images: &[Frame],
        max_tokens: u32,
        on_text: &mut OnText,
    ) -> Result<Timing, String> {
        let key = need_key(&self.key, "Anthropic", "ANTHROPIC_API_KEY")?;
        let mut clock = Clock::new();
        let mut r = post_json_stream(
            &format!("{}/messages", self.base),
            &[
                ("x-api-key", key),
                ("anthropic-version", "2023-06-01".into()),
            ],
            &self.payload(messages, images, max_tokens),
        )
        .map_err(|e| plain_error("Anthropic", &self.model, &e))?;
        clock.headers();
        let mut finished = false;
        sse(&mut *r, &mut |d| {
            let ev: Value =
                serde_json::from_str(d).map_err(|e| format!("Anthropic: bad event: {e}"))?;
            match ev["type"].as_str().unwrap_or("") {
                "content_block_delta" if ev["delta"]["type"] == "text_delta" => {
                    if let Some(t) = ev["delta"]["text"].as_str() {
                        clock.token();
                        if !on_text(t) {
                            finished = true;
                            return Ok(false);
                        }
                    }
                }
                "message_start" => {
                    clock.t.input_tokens = ev["message"]["usage"]["input_tokens"].as_u64()
                }
                "message_delta" => clock.t.output_tokens = ev["usage"]["output_tokens"].as_u64(),
                "error" => {
                    return Err(format!(
                        "Anthropic error: {}",
                        ev["error"]["type"].as_str().unwrap_or("unknown")
                    ));
                }
                "message_stop" => {
                    finished = true;
                    return Ok(false);
                }
                _ => {}
            }
            Ok(true)
        })?;
        if !finished {
            return Err("Anthropic: stream ended before message_stop".into());
        }
        Ok(clock.done())
    }
}

// ---------------------------------------------------------------- Gemini

pub struct Gemini {
    pub model: String,
    pub key: Option<String>,
    pub base: String,
    pub thinking: Mutex<Option<Value>>,
}

impl Gemini {
    /// Lowest-latency thinking for a control loop: Flash 2.x takes a zero
    /// budget, Gemini 3+ a minimal level; Pro models keep their defaults.
    pub fn default_thinking(model: &str) -> Option<Value> {
        if !model.contains("flash") {
            return None;
        }
        let major = model
            .split("gemini-")
            .nth(1)
            .and_then(|r| {
                r.chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse::<u32>()
                    .ok()
            })
            .unwrap_or(2);
        Some(if major < 3 {
            json!({"thinkingBudget": 0})
        } else {
            json!({"thinkingLevel": "minimal"})
        })
    }

    pub fn payload(
        messages: &[Message],
        images: &[Frame],
        max_tokens: u32,
        thinking: Option<&Value>,
    ) -> Value {
        let system: Vec<&str> = messages
            .iter()
            .filter(|m| m.role == "system")
            .map(|m| m.content.as_str())
            .collect();
        let mut contents: Vec<Value> = messages
            .iter()
            .filter(|m| m.role != "system")
            .map(|m| json!({"role": if m.role == "assistant" { "model" } else { "user" }, "parts": [{"text": m.content}]}))
            .collect();
        if !images.is_empty() {
            if contents.last().is_none_or(|m| m["role"] != "user") {
                contents.push(json!({"role": "user", "parts": []}));
            }
            let last = contents.last_mut().unwrap();
            let mut parts: Vec<Value> = images
                .iter()
                .map(|f| json!({"inline_data": {"mime_type": "image/jpeg", "data": f.b64()}}))
                .collect();
            parts.extend(last["parts"].as_array().cloned().unwrap_or_default());
            last["parts"] = Value::Array(parts);
        }
        let mut generation = json!({"maxOutputTokens": max_tokens, "temperature": 0.2});
        if let Some(t) = thinking {
            generation["thinkingConfig"] = t.clone();
        }
        let mut p = json!({"contents": contents, "generationConfig": generation});
        if !system.is_empty() {
            p["systemInstruction"] = json!({"parts": [{"text": system.join("\n\n")}]});
        }
        p
    }
}

impl Provider for Gemini {
    fn name(&self) -> String {
        format!("gemini:{}", self.model)
    }
    fn space(&self) -> Space {
        Space::Norm1000
    }
    fn stream(
        &self,
        messages: &[Message],
        images: &[Frame],
        max_tokens: u32,
        on_text: &mut OnText,
    ) -> Result<Timing, String> {
        let key = need_key(&self.key, "Gemini", "GEMINI_API_KEY")?;
        let url = format!(
            "{}/models/{}:streamGenerateContent?alt=sse",
            self.base, self.model
        );
        loop {
            let thinking = self.thinking.lock().unwrap().clone();
            let mut clock = Clock::new();
            let mut yielded = false;
            let res = post_json_stream(
                &url,
                &[("x-goog-api-key", key.clone())],
                &Self::payload(messages, images, max_tokens, thinking.as_ref()),
            )
            .and_then(|mut r| {
                clock.headers();
                sse(&mut *r, &mut |d| {
                    let ev: Value =
                        serde_json::from_str(d).map_err(|e| format!("bad event: {e}"))?;
                    if let Some(err) = ev.get("error") {
                        return Err(format!(
                            "Gemini error: {}",
                            err["status"].as_str().unwrap_or("unknown")
                        ));
                    }
                    for cand in ev["candidates"].as_array().into_iter().flatten() {
                        for part in cand["content"]["parts"].as_array().into_iter().flatten() {
                            if let Some(t) = part["text"].as_str()
                                && part["thought"] != json!(true)
                                && !t.is_empty()
                            {
                                clock.token();
                                yielded = true;
                                if !on_text(t) {
                                    return Ok(false);
                                }
                            }
                        }
                    }
                    if let Some(u) = ev.get("usageMetadata") {
                        clock.t.input_tokens = u["promptTokenCount"].as_u64();
                        clock.t.output_tokens = u["candidatesTokenCount"].as_u64();
                    }
                    Ok(true)
                })
            });
            match res {
                Ok(()) => return Ok(clock.done()),
                // Some models reject a thinking setting with HTTP 400: drop it once and retry.
                Err(e) if thinking.is_some() && !yielded && e.contains("HTTP 400") => {
                    *self.thinking.lock().unwrap() = None;
                }
                Err(e) => return Err(plain_error("Gemini", &self.model, &e)),
            }
        }
    }
}

/// A failed model call as a plain sentence: bad key, unknown model, no network.
pub fn plain_error(vendor: &str, model: &str, e: &str) -> String {
    let label = match vendor {
        "openrouter" => "OpenRouter",
        "ollama" => "Ollama",
        "lmstudio" => "LM Studio",
        v => v,
    };
    let (status, body) = crate::audio::split_http_error(e);
    if status.is_none() && !e.to_lowercase().contains("network") && !e.contains("timed out") {
        return format!("{label}: {}", crate::config::redact(e));
    }
    crate::audio::describe_http_error(label, status, body, model)
}

// ------------------------------------------------ OpenAI-compatible servers

pub struct Compatible {
    pub vendor: String,
    pub model: String,
    pub key: Option<String>,
    pub base: String,
    pub space: Space,
    /// From config. "" means not sent. OpenRouter never sends it.
    pub reasoning_effort: String,
}

impl Compatible {
    pub fn payload(
        vendor: &str,
        model: &str,
        messages: &[Message],
        images: &[Frame],
        max_tokens: u32,
        reasoning_effort: &str,
    ) -> Value {
        let mut out: Vec<Value> = messages
            .iter()
            .map(|m| json!({"role": m.role, "content": m.content}))
            .collect();
        if !images.is_empty() {
            if out.last().is_none_or(|m| m["role"] != "user") {
                out.push(json!({"role": "user", "content": ""}));
            }
            let last = out.last_mut().unwrap();
            let text = last["content"].as_str().unwrap_or("").to_string();
            let mut parts: Vec<Value> = images
                .iter()
                .map(|f| json!({"type": "image_url", "image_url": {"url": f.data_url()}}))
                .collect();
            if !text.is_empty() {
                parts.push(json!({"type": "text", "text": text}));
            }
            last["content"] = Value::Array(parts);
        }
        let mut body = json!({"model": model, "messages": out, "stream": true, "max_tokens": max_tokens, "temperature": 0.2,
               "stream_options": {"include_usage": true}});
        // OpenRouter uses this same chat body and must not receive the field.
        let effort = reasoning_effort.trim();
        if !effort.is_empty()
            && matches!(
                vendor,
                "ollama" | "lmstudio" | "vllm" | "openai-compatible"
            )
        {
            body["reasoning_effort"] = json!(effort);
        }
        body
    }
}

impl Provider for Compatible {
    fn name(&self) -> String {
        format!("{}:{}", self.vendor, self.model)
    }
    fn space(&self) -> Space {
        self.space
    }
    fn stream(
        &self,
        messages: &[Message],
        images: &[Frame],
        max_tokens: u32,
        on_text: &mut OnText,
    ) -> Result<Timing, String> {
        let mut headers = Vec::new();
        if let Some(k) = &self.key {
            headers.push(("Authorization", format!("Bearer {k}")));
        } else if self.vendor == "openrouter" {
            return Err(
                "No OpenRouter API key. Add one in Settings > API keys from the tray menu, or set OPENROUTER_API_KEY.".into(),
            );
        }
        if self.vendor == "openrouter" {
            headers.push(("X-Title", "OpenDive for Windows".to_string()));
        }
        let mut clock = Clock::new();
        let mut r = post_json_stream(
            &format!("{}/chat/completions", self.base),
            &headers,
            &Self::payload(
                &self.vendor,
                &self.model,
                messages,
                images,
                max_tokens,
                &self.reasoning_effort,
            ),
        )
        .map_err(|e| plain_error(&self.vendor, &self.model, &e))?;
        clock.headers();
        sse(&mut *r, &mut |d| {
            if d == "[DONE]" {
                return Ok(false);
            }
            let ev: Value = serde_json::from_str(d).map_err(|e| format!("bad event: {e}"))?;
            if let Some(err) = ev.get("error") {
                let msg = err["message"]
                    .as_str()
                    .map(String::from)
                    .unwrap_or_else(|| err.to_string());
                return Err(redact(&format!(
                    "{} error: {}",
                    self.vendor,
                    msg.chars().take(200).collect::<String>()
                )));
            }
            for ch in ev["choices"].as_array().into_iter().flatten() {
                if let Some(t) = ch["delta"]["content"].as_str()
                    && !t.is_empty()
                {
                    clock.token();
                    if !on_text(t) {
                        return Ok(false);
                    }
                }
            }
            if let Some(u) = ev.get("usage").filter(|u| u.is_object()) {
                clock.t.input_tokens = u["prompt_tokens"].as_u64();
                clock.t.output_tokens = u["completion_tokens"].as_u64();
            }
            Ok(true)
        })?;
        Ok(clock.done())
    }
}

// ------------------------------------------------------------------ Fake

/// A scripted model. `demo()` plans a harmless dry run on whatever screen it
/// is shown; `scripted()` replays given replies, one per call (tests).
pub struct Fake {
    script: Option<Vec<String>>,
    calls: Mutex<Vec<Vec<Message>>>,
    space: Space,
}

impl Fake {
    pub fn demo() -> Self {
        Fake {
            script: None,
            calls: Mutex::new(Vec::new()),
            space: Space::Pixels,
        }
    }
    pub fn scripted(replies: &[&str]) -> Self {
        Fake {
            script: Some(replies.iter().map(|s| s.to_string()).collect()),
            calls: Mutex::new(Vec::new()),
            space: Space::Pixels,
        }
    }
    /// One planner reply per turn; turns are separated by a line of `---`.
    /// A UTF-8 byte-order mark (Windows PowerShell's `Set-Content`) is ignored
    /// (upstream #305).
    pub fn from_file(path: &str) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("fake script {path}: {e}"))?;
        Ok(Self::from_script_text(&text))
    }
    pub fn from_script_text(text: &str) -> Self {
        let text = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
        let mut turns = vec![String::new()];
        for line in text.lines() {
            if line.trim() == "---" {
                turns.push(String::new());
            } else {
                let t = turns.last_mut().unwrap();
                t.push_str(line);
                t.push('\n');
            }
        }
        let turns: Vec<String> = turns.into_iter().filter(|t| !t.trim().is_empty()).collect();
        Fake {
            script: Some(turns),
            calls: Mutex::new(Vec::new()),
            space: Space::Pixels,
        }
    }
    pub fn with_space(mut self, s: Space) -> Self {
        self.space = s;
        self
    }
    pub fn calls(&self) -> Vec<Vec<Message>> {
        self.calls.lock().unwrap().clone()
    }

    fn demo_reply(context: &str) -> String {
        // "Screenshot: 1280x720 px ..." -> plan around the centre.
        let (w, h) = context
            .lines()
            .find_map(|l| l.strip_prefix("Screenshot: "))
            .and_then(|l| l.split_whitespace().next())
            .and_then(|s| s.split_once('x'))
            .and_then(|(a, b)| Some((a.parse::<i64>().ok()?, b.parse::<i64>().ok()?)))
            .unwrap_or((1280, 720));
        let turn2 = context.contains("Confirmed commands: ")
            && !context.contains("Confirmed commands: none");
        if context.contains("Mode: guide") {
            return format!(
                "say \"This is a demo answer. Here is the middle of your screen.\"\npoint {} {} \"Middle\"\ncircle {} {} 60\n",
                w / 2,
                h / 2,
                w / 2,
                h / 2
            );
        }
        if turn2 {
            return "done \"Demo finished: that is how a plan looks. Pick a real model in Settings to do real work.\"\n".into();
        }
        format!(
            "say \"This is a dry run. Watch where I would act.\"\nmove {} {}\nclick {} {}\ntype \"Hello from OpenDive\"\npress ctrl+a\nwait 300\n",
            w / 4,
            h / 4,
            w / 2,
            h / 2
        )
    }
}

impl Provider for Fake {
    fn name(&self) -> String {
        if self.script.is_some() {
            "fake:scripted".into()
        } else {
            "fake:demo".into()
        }
    }
    fn space(&self) -> Space {
        self.space
    }
    fn stream(
        &self,
        messages: &[Message],
        _images: &[Frame],
        _max_tokens: u32,
        on_text: &mut OnText,
    ) -> Result<Timing, String> {
        let mut clock = Clock::new();
        let n = {
            let mut c = self.calls.lock().unwrap();
            c.push(messages.to_vec());
            c.len() - 1
        };
        let text = match &self.script {
            Some(s) => s
                .get(n)
                .cloned()
                .unwrap_or_else(|| "done \"script ended\"\n".into()),
            None => Self::demo_reply(
                &messages
                    .last()
                    .map(|m| m.content.clone())
                    .unwrap_or_default(),
            ),
        };
        clock.headers();
        // Small chunks, cut mid-line, as a real stream arrives.
        let chars: Vec<char> = text.chars().collect();
        for chunk in chars.chunks(7) {
            clock.token();
            if !on_text(&chunk.iter().collect::<String>()) {
                break;
            }
        }
        Ok(clock.done())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn frame() -> Frame {
        Frame {
            seq: 1,
            t: 0.0,
            width: 2,
            height: 2,
            jpeg: Arc::new(vec![1, 2, 3]),
            region: [0, 0, 2, 2],
            display: "0".into(),
        }
    }

    #[test]
    fn payloads_put_images_in_the_last_user_turn() {
        let msgs = [Message::system("sys"), Message::user("ctx")];
        let f = [frame()];
        let o = OpenAI {
            model: "m".into(),
            key: None,
            base: String::new(),
        }
        .payload(&msgs, &f, 100);
        assert_eq!(o["input"][1]["content"][0]["text"], "ctx");
        assert_eq!(o["input"][1]["content"][1]["type"], "input_image");
        assert!(o.get("reasoning_effort").is_none());
        let a = Anthropic {
            model: "m".into(),
            key: None,
            base: String::new(),
        }
        .payload(&msgs, &f, 100);
        assert_eq!(a["system"], "sys");
        assert_eq!(a["messages"][0]["content"][0]["type"], "image");
        assert_eq!(a["messages"][0]["content"][1]["text"], "ctx");
        assert!(a.get("reasoning_effort").is_none());
        let g = Gemini::payload(&msgs, &f, 100, Some(&json!({"thinkingLevel": "minimal"})));
        assert_eq!(g["systemInstruction"]["parts"][0]["text"], "sys");
        assert_eq!(g["contents"][0]["parts"][0]["inline_data"]["data"], "AQID");
        assert_eq!(
            g["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "minimal"
        );
        assert!(g.get("reasoning_effort").is_none());
        let c = Compatible::payload("ollama", "m", &msgs, &f, 100, "");
        assert_eq!(c["messages"][1]["content"][0]["type"], "image_url");
        assert_eq!(c["messages"][1]["content"][1]["text"], "ctx");
        assert!(c.get("reasoning_effort").is_none());
    }

    #[test]
    fn reasoning_effort_is_only_on_chat_completions() {
        let msgs = [Message::user("hi")];
        for vendor in ["ollama", "lmstudio", "vllm", "openai-compatible"] {
            let p = Compatible::payload(vendor, "m", &msgs, &[], 20, "  low  ");
            assert_eq!(p["reasoning_effort"], "low", "{vendor}");
            let blank = Compatible::payload(vendor, "m", &msgs, &[], 20, "   ");
            assert!(blank.get("reasoning_effort").is_none(), "{vendor}");
        }
        let router = Compatible::payload("openrouter", "m", &msgs, &[], 20, "low");
        assert!(router.get("reasoning_effort").is_none());
    }

    #[test]
    fn registry_and_thinking() {
        let cfg = Config::default();
        assert_eq!(
            get_provider("gemini:gemini-3.1-flash-lite", &cfg)
                .unwrap()
                .space(),
            Space::Norm1000
        );
        assert_eq!(
            get_provider("openrouter:google/gemini-3.1-flash-lite", &cfg)
                .unwrap()
                .space(),
            Space::Norm1000
        );
        assert_eq!(
            get_provider("ollama:qwen3-vl:8b", &cfg).unwrap().name(),
            "ollama:qwen3-vl:8b"
        );
        assert!(get_provider("nope:x", &cfg).is_err());
        assert!(get_provider("openai", &cfg).is_err());
        assert_eq!(
            Gemini::default_thinking("gemini-2.5-flash"),
            Some(json!({"thinkingBudget": 0}))
        );
        assert_eq!(Gemini::default_thinking("gemini-3.5-pro"), None);
    }

    #[test]
    fn fake_script_file() {
        let f = Fake::from_script_text(
            "\u{feff}open \"notepad\"\r\nwait 500\r\n---\r\ndone \"ok\"\r\n",
        );
        let mut got = Vec::new();
        for _ in 0..3 {
            let mut t = String::new();
            f.stream(&[Message::user("x")], &[], 10, &mut |c| {
                t.push_str(c);
                true
            })
            .unwrap();
            got.push(t);
        }
        assert_eq!(got[0], "open \"notepad\"\nwait 500\n");
        assert_eq!(got[1], "done \"ok\"\n");
        assert!(got[2].contains("script ended"));
    }

    #[test]
    fn fake_streams_in_chunks() {
        let f = Fake::scripted(&["click 1 2\ndone \"x\"\n"]);
        let mut got = Vec::new();
        f.stream(&[Message::user("hi")], &[], 10, &mut |t| {
            got.push(t.to_string());
            true
        })
        .unwrap();
        assert!(got.len() > 1);
        assert_eq!(got.concat(), "click 1 2\ndone \"x\"\n");
    }
}
