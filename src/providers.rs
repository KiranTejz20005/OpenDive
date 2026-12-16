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
use crate::http::{finish_in_background, post_json_stream, split_status, sse};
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
            effort: Mutex::new(OpenAI::default_effort(&model)),
            model,
            key: cfg.api_key("openai"),
            base: cfg.base_url("openai")?,
        }),
        "anthropic" | "claude" => Box::new(Anthropic {
            fast: Mutex::new(Anthropic::default_fast(&model)),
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
                reasoning: Mutex::new(Compatible::default_reasoning(&vendor, &model)),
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

/// A raw HTTP error (before [`plain_error`]) that is a 400 whose body names
/// one of `words`: the server refused a latency setting, not the request.
/// Only the status line's own prefix counts, not "HTTP 400" in a body.
fn refused_setting(e: &str, words: &[&str]) -> bool {
    let Some((400, body)) = split_status(e) else {
        return false;
    };
    let body = body.to_ascii_lowercase();
    words.iter().any(|w| body.contains(w))
}

/// Major and minor version in a model id: `gemini-3.1-flash-lite` -> (3, 1),
/// `gpt-5-mini` -> (5, 0), `claude-haiku-5-5` (after `prefix`) -> (5, 5).
fn version_after(model: &str, prefix: &str) -> Option<(u32, u32)> {
    let rest = &model[model.find(prefix)? + prefix.len()..];
    let major: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    let major = major.parse().ok()?;
    let tail = &rest[rest
        .char_indices()
        .find(|(_, c)| !c.is_ascii_digit())
        .map(|(i, _)| i)
        .unwrap_or(rest.len())..];
    let minor = tail
        .strip_prefix(['.', '-'])
        .map(|t| {
            t.chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
        })
        .filter(|m| !m.is_empty() && m.len() <= 2)
        .and_then(|m| m.parse().ok())
        .unwrap_or(0);
    Some((major, minor))
}

fn need_key(key: &Option<String>, vendor: &str, env: &str) -> Result<String, String> {
    key.clone().ok_or_else(|| {
        format!(
            "No {vendor} API key. {}, or set {env}.",
            crate::config::add_key_hint(vendor)
        )
    })
}

// ---------------------------------------------------------------- OpenAI

pub struct OpenAI {
    pub model: String,
    pub key: Option<String>,
    pub base: String,
    /// `reasoning.effort` sent with each request; None sends none. Dropped
    /// for good when the model refuses it.
    pub effort: Mutex<Option<&'static str>>,
}

impl OpenAI {
    /// Reasoning models (gpt-5 and later, o-series) default to `medium`
    /// effort, which delays the first token by seconds. A planner writes a
    /// few command lines per turn: `low` is OpenAI's advice for latency-
    /// sensitive agentic work and every current reasoning model takes it.
    /// Other models (gpt-4.1, gpt-4o) reject the field: None.
    pub fn default_effort(model: &str) -> Option<&'static str> {
        let m = model.to_ascii_lowercase();
        let m = m.rsplit('/').next().unwrap_or(&m);
        let reasoning = match m.strip_prefix("gpt-") {
            Some(rest) => {
                version_after(rest, "").is_some_and(|(major, _)| major >= 5) && !m.contains("chat")
            }
            None => {
                let mut c = m.chars();
                c.next() == Some('o') && c.next().is_some_and(|d| d.is_ascii_digit())
            }
        };
        reasoning.then_some("low")
    }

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
        let mut p = json!({"model": self.model, "input": items, "stream": true, "store": false, "max_output_tokens": max_tokens});
        if let Some(effort) = *self.effort.lock().unwrap() {
            p["reasoning"] = json!({"effort": effort});
        }
        p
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
        let url = format!("{}/responses", self.base);
        let headers = [("Authorization", format!("Bearer {key}"))];
        let mut r = loop {
            match post_json_stream(&url, &headers, &self.payload(messages, images, max_tokens)) {
                Ok(r) => break r,
                // A model that takes no reasoning setting: send none from now on.
                Err(e)
                    if self.effort.lock().unwrap().is_some()
                        && refused_setting(&e, &["reasoning", "effort"]) =>
                {
                    *self.effort.lock().unwrap() = None;
                }
                Err(e) => return Err(plain_error("OpenAI", &self.model, &e)),
            }
        };
        clock.headers();
        let mut finished = false;
        let mut completed = false;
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
                    completed = true;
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
        if completed {
            // Keep the connection for the next turn.
            finish_in_background(r);
        }
        Ok(clock.done())
    }
}

// ------------------------------------------------------------- Anthropic

pub struct Anthropic {
    pub model: String,
    pub key: Option<String>,
    pub base: String,
    /// Fields merged into each request for a fast first token (`thinking`,
    /// `output_config`); None sends none. Dropped for good when refused.
    pub fast: Mutex<Option<Value>>,
}

impl Anthropic {
    /// Current Claude models think by default (adaptive thinking, effort
    /// `medium` or `high`), which holds back the first text token. A planner
    /// needs little: effort `low` where the model takes `effort` (Claude 4.6
    /// and later, Haiku 5 and later), and on Haiku 5.x thinking off too (it
    /// accepts `disabled` at effort `high` or below). Opus 5.5, Sonnet 5.5
    /// and Fable reject `disabled`, so they only get the lower effort.
    /// Older models (Haiku 4.5, Sonnet 4.5) reject `effort`: None.
    pub fn default_fast(model: &str) -> Option<Value> {
        let m = model.to_ascii_lowercase();
        let family = ["haiku", "sonnet", "opus", "fable", "mythos"]
            .into_iter()
            .find(|f| m.contains(&format!("claude-{f}")))?;
        let v = version_after(&m, &format!("claude-{family}-")).unwrap_or((0, 0));
        let effort = match family {
            "fable" | "mythos" => true,
            "haiku" => v.0 >= 5,
            _ => v >= (4, 6),
        };
        if !effort {
            return None;
        }
        let mut f = json!({"output_config": {"effort": "low"}});
        if family == "haiku" {
            f["thinking"] = json!({"type": "disabled"});
        }
        Some(f)
    }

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
        if let Some(Value::Object(fast)) = &*self.fast.lock().unwrap() {
            for (k, v) in fast {
                p[k] = v.clone();
            }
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
        let url = format!("{}/messages", self.base);
        let headers = [
            ("x-api-key", key),
            ("anthropic-version", "2023-06-01".into()),
        ];
        let mut r = loop {
            match post_json_stream(&url, &headers, &self.payload(messages, images, max_tokens)) {
                Ok(r) => break r,
                // The model refused a latency setting: send the plain request from now on.
                Err(e)
                    if self.fast.lock().unwrap().is_some()
                        && refused_setting(&e, &["thinking", "effort", "output_config"]) =>
                {
                    *self.fast.lock().unwrap() = None;
                }
                Err(e) => return Err(plain_error("Anthropic", &self.model, &e)),
            }
        };
        clock.headers();
        let mut finished = false;
        let mut stopped = false;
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
                    stopped = true;
                    return Ok(false);
                }
                _ => {}
            }
            Ok(true)
        })?;
        if !finished {
            return Err("Anthropic: stream ended before message_stop".into());
        }
        if stopped {
            finish_in_background(r);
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
    /// budget; Gemini 3+ Flash-Lite and Flash up to 3.6 the `minimal` level;
    /// later Flash models (3.8 Flash lists low, medium and high) `low`.
    /// Gemini 3 Flash otherwise defaults to `high` and 3.6 Flash to `medium`.
    /// Pro models keep their defaults.
    pub fn default_thinking(model: &str) -> Option<Value> {
        if !model.contains("flash") {
            return None;
        }
        let (major, minor) = version_after(model, "gemini-").unwrap_or((2, 0));
        Some(if major < 3 {
            json!({"thinkingBudget": 0})
        } else if model.contains("lite") || (major == 3 && minor <= 6) {
            json!({"thinkingLevel": "minimal"})
        } else {
            json!({"thinkingLevel": "low"})
        })
    }

    /// What to try after a 400 for `thinking`: `minimal` -> `low` (a model
    /// without the minimal level), anything else -> the model's default.
    fn thinking_fallback(thinking: &Value) -> Option<Value> {
        (thinking["thinkingLevel"] == "minimal").then(|| json!({"thinkingLevel": "low"}))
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
                // Some models reject a thinking setting with HTTP 400: step
                // down once (minimal -> low -> the default) and retry. Only
                // the status line counts, not "HTTP 400" in a stream event.
                Err(e) if !yielded && e.starts_with("HTTP 400") => {
                    let Some(t) = thinking else {
                        return Err(plain_error("Gemini", &self.model, &e));
                    };
                    *self.thinking.lock().unwrap() = Self::thinking_fallback(&t);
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
    /// OpenRouter's `reasoning` object for a fast first token; None sends
    /// none. Dropped for good when refused.
    pub reasoning: Mutex<Option<Value>>,
}

impl Compatible {
    /// OpenRouter passes a `reasoning` object to the model. Gemini Flash
    /// models think by default (3 Flash at `high`); OpenRouter maps
    /// `effort` straight to Gemini's thinking level (and to the nearest one
    /// a model supports), so they get the same level as the Gemini adapter.
    /// OpenAI reasoning models get `low`, as on the Responses API. Others
    /// (Claude, Qwen ...) keep their defaults: `minimal` would turn
    /// reasoning on for a model that has it off.
    pub fn default_reasoning(vendor: &str, model: &str) -> Option<Value> {
        if vendor != "openrouter" {
            return None;
        }
        let m = model.to_ascii_lowercase();
        if let Some(rest) = m.strip_prefix("google/") {
            let t = Gemini::default_thinking(rest)?;
            // Gemini 2.x Flash takes a zero budget: no reasoning.
            let effort = t["thinkingLevel"].as_str().unwrap_or("none");
            return Some(json!({"effort": effort}));
        }
        if let Some(rest) = m.strip_prefix("openai/") {
            return OpenAI::default_effort(rest).map(|e| json!({"effort": e}));
        }
        None
    }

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
            && matches!(vendor, "ollama" | "lmstudio" | "vllm" | "openai-compatible")
        {
            body["reasoning_effort"] = json!(effort);
        }
        body
    }

    fn body(&self, messages: &[Message], images: &[Frame], max_tokens: u32) -> Value {
        let mut b = Self::payload(
            &self.vendor,
            &self.model,
            messages,
            images,
            max_tokens,
            &self.reasoning_effort,
        );
        if let Some(r) = &*self.reasoning.lock().unwrap() {
            b["reasoning"] = r.clone();
        }
        b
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
            return Err(format!(
                "No OpenRouter API key. {}, or set OPENROUTER_API_KEY.",
                crate::config::add_key_hint("openrouter")
            ));
        }
        if self.vendor == "openrouter" {
            headers.push(("X-Title", "OpenDive for Windows".to_string()));
        }
        let mut clock = Clock::new();
        let url = format!("{}/chat/completions", self.base);
        let mut r = loop {
            match post_json_stream(&url, &headers, &self.body(messages, images, max_tokens)) {
                Ok(r) => break r,
                Err(e)
                    if self.reasoning.lock().unwrap().is_some()
                        && refused_setting(&e, &["reasoning", "effort"]) =>
                {
                    *self.reasoning.lock().unwrap() = None;
                }
                Err(e) => return Err(plain_error(&self.vendor, &self.model, &e)),
            }
        };
        clock.headers();
        let mut done = false;
        sse(&mut *r, &mut |d| {
            if d == "[DONE]" {
                done = true;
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
        if done {
            finish_in_background(r);
        }
        Ok(clock.done())
    }
}

// ------------------------------------------------------------------ Warm

/// A cheap request that opens the connection the first real request to
/// `spec` will reuse, with its headers. None: no network to warm (the demo,
/// a server on this computer) or no key (the real request fails before it
/// connects).
fn warm_target(spec: &str, cfg: &Config) -> Option<(String, Vec<(&'static str, String)>)> {
    let (vendor, model) = split_spec(spec);
    let model = model.trim_start_matches("models/").to_string();
    let base = cfg.base_url(&vendor).ok()?;
    if crate::http::is_loopback(&base) {
        return None; // no TLS handshake to save
    }
    let key = cfg.api_key(&vendor);
    Some(match vendor.as_str() {
        "openai" | "openai-responses" => (
            format!("{base}/models/{model}"),
            vec![("Authorization", format!("Bearer {}", key?))],
        ),
        "anthropic" | "claude" => (
            format!("{base}/models/{model}"),
            vec![
                ("x-api-key", key?),
                ("anthropic-version", "2023-06-01".into()),
            ],
        ),
        "gemini" | "google" => (
            format!("{base}/models/{model}"),
            vec![("x-goog-api-key", key?)],
        ),
        // Small and authenticated: the key's own record.
        "openrouter" => (
            format!("{base}/key"),
            vec![("Authorization", format!("Bearer {}", key?))],
        ),
        "openai-compatible" | "vllm" | "lmstudio" | "ollama" => (
            format!("{base}/models"),
            key.map(|k| vec![("Authorization", format!("Bearer {k}"))])
                .unwrap_or_default(),
        ),
        _ => return None,
    })
}

/// Hosts warmed lately, so a key held down again and again does not send a
/// request each time.
static WARMED: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());
const WARM_AGAIN_AFTER_S: f64 = 20.0;
const WARM_TIMEOUT_S: u64 = 3;

/// Open the connections the next request will use, on background threads:
/// the planner's host (after the same no-key switch the app makes), a
/// remote decider's, and speech to text's when it is Gemini or OpenAI. The
/// first real request then skips DNS, TCP and the TLS handshake (and a
/// proxy's CONNECT): ureq keeps the connection in its pool. Returns at once;
/// nothing about the screen or the user is sent, results are ignored, keys
/// are never logged. Call at startup, after a key is saved, and when the
/// push-to-talk key goes down.
pub fn warm(cfg: &Config) {
    let mut cfg = cfg.clone();
    std::thread::spawn(move || {
        cfg.auto_pick();
        let mut specs = vec![cfg.provider.clone()];
        let decider = cfg.decider.trim();
        if !(decider.is_empty() || decider == "local" || decider.starts_with("nemotron")) {
            specs.push(decider.trim_start_matches("structured:").to_string());
        }
        if matches!(
            split_spec(&cfg.stt).0.as_str(),
            "gemini" | "google" | "openai"
        ) {
            specs.push(cfg.stt.clone());
        }
        let mut hosts = Vec::new();
        for spec in specs {
            let Some((url, headers)) = warm_target(&spec, &cfg) else {
                continue;
            };
            let host = crate::http::host_of(&url);
            if hosts.contains(&host) {
                continue;
            }
            {
                let mut w = WARMED.lock().unwrap();
                w.retain(|(_, t)| t.elapsed().as_secs_f64() < WARM_AGAIN_AFTER_S);
                if w.iter().any(|(h, _)| *h == host) {
                    continue;
                }
                w.push((host.clone(), Instant::now()));
            }
            hosts.push(host);
            std::thread::spawn(move || {
                let _ = crate::http::warm(
                    &url,
                    &headers,
                    std::time::Duration::from_secs(WARM_TIMEOUT_S),
                );
            });
        }
    });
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
            return "done \"Demo finished: that is how a plan looks. Pick a real model to do real work.\"\n".into();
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
            effort: Mutex::new(None),
        }
        .payload(&msgs, &f, 100);
        assert_eq!(o["input"][1]["content"][0]["text"], "ctx");
        assert_eq!(o["input"][1]["content"][1]["type"], "input_image");
        assert!(o.get("reasoning_effort").is_none());
        let a = Anthropic {
            model: "m".into(),
            key: None,
            base: String::new(),
            fast: Mutex::new(None),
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
    fn planner_payloads_ask_for_a_fast_first_token() {
        let msgs = [Message::user("hi")];
        // OpenAI: reasoning models get low effort; others get no field.
        assert_eq!(OpenAI::default_effort("gpt-6-luna"), Some("low"));
        assert_eq!(OpenAI::default_effort("gpt-5.5"), Some("low"));
        assert_eq!(OpenAI::default_effort("o4-mini"), Some("low"));
        assert_eq!(OpenAI::default_effort("gpt-4.1"), None);
        assert_eq!(OpenAI::default_effort("gpt-4o"), None);
        assert_eq!(OpenAI::default_effort("gpt-5-chat-latest"), None);
        let o = OpenAI {
            model: "gpt-6-luna".into(),
            key: None,
            base: String::new(),
            effort: Mutex::new(OpenAI::default_effort("gpt-6-luna")),
        };
        assert_eq!(o.payload(&msgs, &[], 600)["reasoning"]["effort"], "low");

        // Anthropic: Haiku 5.x thinks off at low effort; other 4.6+ models
        // get low effort only; Haiku 4.5 gets neither.
        let h = Anthropic::default_fast("claude-haiku-5-5").unwrap();
        assert_eq!(h["thinking"]["type"], "disabled");
        assert_eq!(h["output_config"]["effort"], "low");
        let s = Anthropic::default_fast("claude-sonnet-5-5").unwrap();
        assert!(s.get("thinking").is_none());
        assert_eq!(s["output_config"]["effort"], "low");
        assert!(
            Anthropic::default_fast("claude-opus-5-5")
                .unwrap()
                .get("thinking")
                .is_none()
        );
        assert!(Anthropic::default_fast("claude-opus-4-6").is_some());
        assert_eq!(Anthropic::default_fast("claude-haiku-4-5"), None);
        assert_eq!(Anthropic::default_fast("claude-sonnet-4-5-20250929"), None);
        let a = Anthropic {
            model: "claude-haiku-5-5".into(),
            key: None,
            base: String::new(),
            fast: Mutex::new(Some(h)),
        };
        let p = a.payload(&msgs, &[], 600);
        assert_eq!(p["thinking"]["type"], "disabled");
        assert_eq!(p["output_config"]["effort"], "low");
        assert_eq!(p["max_tokens"], 600);

        // Gemini: the lowest level each Flash model lists.
        assert_eq!(
            Gemini::default_thinking("gemini-3.1-flash-lite"),
            Some(json!({"thinkingLevel": "minimal"}))
        );
        assert_eq!(
            Gemini::default_thinking("gemini-3-flash-preview"),
            Some(json!({"thinkingLevel": "minimal"}))
        );
        assert_eq!(
            Gemini::default_thinking("gemini-3.8-flash"),
            Some(json!({"thinkingLevel": "low"}))
        );
        assert_eq!(
            Gemini::thinking_fallback(&json!({"thinkingLevel": "minimal"})),
            Some(json!({"thinkingLevel": "low"}))
        );
        assert_eq!(
            Gemini::thinking_fallback(&json!({"thinkingLevel": "low"})),
            None
        );

        // OpenRouter: the default planner (Gemini 3.1 Flash-Lite) thinks minimally.
        assert_eq!(
            Compatible::default_reasoning("openrouter", "google/gemini-3.1-flash-lite"),
            Some(json!({"effort": "minimal"}))
        );
        assert_eq!(
            Compatible::default_reasoning("openrouter", "google/gemini-2.5-flash"),
            Some(json!({"effort": "none"}))
        );
        assert_eq!(
            Compatible::default_reasoning("openrouter", "openai/gpt-6-luna"),
            Some(json!({"effort": "low"}))
        );
        assert_eq!(
            Compatible::default_reasoning("openrouter", "anthropic/claude-haiku-5-5"),
            None
        );
        assert_eq!(
            Compatible::default_reasoning("openrouter", "qwen/qwen3-vl-8b"),
            None
        );
        assert_eq!(
            Compatible::default_reasoning("ollama", "google/gemini-3.1-flash-lite"),
            None
        );
        let cfg = Config::default();
        let p = get_provider("openrouter:google/gemini-3.1-flash-lite", &cfg).unwrap();
        assert_eq!(p.name(), "openrouter:google/gemini-3.1-flash-lite");
    }

    #[test]
    fn only_a_refused_setting_is_retried() {
        let w = &["reasoning", "effort"];
        assert!(refused_setting(
            "HTTP 400 from api.openai.com: Unsupported parameter: 'reasoning.effort'",
            w
        ));
        assert!(!refused_setting(
            "HTTP 400 from api.openai.com: image too large",
            w
        ));
        assert!(!refused_setting(
            "HTTP 401 from api.openai.com: reasoning",
            w
        ));
        assert!(!refused_setting("network error: reasoning", w));
    }

    /// Serves `replies` (status, body) to successive requests on this
    /// computer, one connection each; returns the base URL and the bodies seen.
    fn sequence_server(replies: Vec<(u16, String)>) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for (status, body) in replies {
                let (s, _) = l.accept().unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut len = 0usize;
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                loop {
                    let mut h = String::new();
                    r.read_line(&mut h).unwrap();
                    let h = h.trim_end().to_string();
                    if h.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        len = v.trim().parse().unwrap();
                    }
                }
                let mut b = vec![0u8; len];
                r.read_exact(&mut b).unwrap();
                tx.send(String::from_utf8_lossy(&b).into_owned()).unwrap();
                let ct = if status == 200 {
                    "text/event-stream"
                } else {
                    "application/json"
                };
                let mut s = s;
                let _ = write!(
                    s,
                    "HTTP/1.1 {status} X\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (format!("http://127.0.0.1:{port}"), rx)
    }

    #[test]
    fn a_refused_latency_setting_is_dropped_and_the_request_retried() {
        let ok = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"wait 1\\n\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{}}\n\n";
        let (base, seen) = sequence_server(vec![
            (400, r#"{"error":{"message":"Unsupported parameter: 'reasoning.effort' is not supported with this model."}}"#.into()),
            (200, ok.into()),
            (200, ok.into()),
        ]);
        let o = OpenAI {
            model: "gpt-5-test".into(),
            key: Some("k".into()),
            base,
            effort: Mutex::new(Some("low")),
        };
        for _ in 0..2 {
            let text = o.complete(&[Message::user("hi")], &[], 50).unwrap();
            assert_eq!(text, "wait 1\n");
        }
        let first: Value = serde_json::from_str(&seen.recv().unwrap()).unwrap();
        assert_eq!(first["reasoning"]["effort"], "low");
        for _ in 0..2 {
            let later: Value = serde_json::from_str(&seen.recv().unwrap()).unwrap();
            assert!(later.get("reasoning").is_none(), "{later}");
        }

        // Any other 400 is an error, sent once.
        let (base, seen) = sequence_server(vec![(
            400,
            r#"{"error":{"message":"image too large"}}"#.into(),
        )]);
        let a = Anthropic {
            model: "claude-haiku-5-5".into(),
            key: Some("k".into()),
            base,
            fast: Mutex::new(Anthropic::default_fast("claude-haiku-5-5")),
        };
        assert!(a.complete(&[Message::user("hi")], &[], 50).is_err());
        let body: Value = serde_json::from_str(&seen.recv().unwrap()).unwrap();
        assert_eq!(body["thinking"]["type"], "disabled");
        assert!(a.fast.lock().unwrap().is_some());
    }

    #[test]
    fn warm_without_a_key_or_network_returns_at_once() {
        // No key for any vendor: nothing is sent. The demo and a local
        // server never warm. None of it may panic or block.
        let mut cfg = Config {
            provider: "fake:demo".into(),
            ..Config::default()
        };
        let t = Instant::now();
        warm(&cfg);
        cfg.provider = "ollama:qwen3-vl:8b".into();
        cfg.decider = "structured:fake:demo".into();
        warm(&cfg);
        assert!(t.elapsed().as_millis() < 200);
        assert!(warm_target("fake:demo", &cfg).is_none());
        assert!(warm_target("ollama:qwen3-vl:8b", &cfg).is_none());
        assert!(warm_target("nope:x", &cfg).is_none());
        std::thread::sleep(std::time::Duration::from_millis(50));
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
