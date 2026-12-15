//! Every model provider and speech-to-text client against a local stand-in
//! server: the request each one sends (path, key header, body) and the way it
//! reads a streamed answer, errors included. No real keys, no network.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc::{Receiver, channel};
use std::thread;

use opendive::config::Config;
use opendive::providers::{Message, get_provider};

struct Seen {
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Serves one request with `status`, `content_type` and `body`; returns the base URL.
fn stub(status: u16, content_type: &str, body: String) -> (String, Receiver<Seen>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let (tx, rx) = channel();
    let ct = content_type.to_string();
    thread::spawn(move || {
        let (s, _) = l.accept().unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
        let mut headers = Vec::new();
        let mut len = 0usize;
        loop {
            let mut h = String::new();
            r.read_line(&mut h).unwrap();
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    len = v.trim().parse().unwrap_or(0);
                }
                headers.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        let mut b = vec![0u8; len];
        r.read_exact(&mut b).unwrap();
        tx.send(Seen {
            path,
            headers,
            body: String::from_utf8_lossy(&b).into_owned(),
        })
        .unwrap();
        let mut s = s;
        let reason = if status == 200 { "OK" } else { "Error" };
        let _ = write!(
            s,
            "HTTP/1.1 {status} {reason}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    });
    (format!("http://127.0.0.1:{port}"), rx)
}

fn sse(events: &[&str]) -> String {
    events.iter().map(|e| format!("data: {e}\n\n")).collect()
}

/// Runs one provider against a stub; returns (streamed text or error, request).
fn run(
    vendor: &str,
    spec: &str,
    status: u16,
    ct: &str,
    body: String,
) -> (Result<String, String>, Seen) {
    let (base, rx) = stub(status, ct, body);
    let env = format!(
        "OPENDIVE_{}_BASE_URL",
        vendor.to_uppercase().replace('-', "_")
    );
    unsafe { std::env::set_var(&env, &base) };
    let cfg = Config::default();
    let p = get_provider(spec, &cfg).unwrap();
    let mut out = String::new();
    let res = p
        .stream(
            &[Message::system("sys"), Message::user("open notepad")],
            &[],
            200,
            &mut |t| {
                out.push_str(t);
                true
            },
        )
        .map(|_| out);
    unsafe { std::env::remove_var(&env) };
    (res, rx.recv().unwrap())
}

// One test so the process-wide env vars never race.
#[test]
fn providers_against_stub_servers() {
    unsafe {
        std::env::set_var("OPENAI_API_KEY", "sk-test-openai");
        std::env::set_var("ANTHROPIC_API_KEY", "sk-ant-test");
        std::env::set_var("GEMINI_API_KEY", "AIza-test");
        std::env::set_var("OPENROUTER_API_KEY", "sk-or-test");
    }

    // OpenAI Responses API.
    let (r, seen) = run(
        "openai",
        "openai:gpt-test",
        200,
        "text/event-stream",
        sse(&[
            r#"{"type":"response.created"}"#,
            r#"{"type":"response.output_text.delta","delta":"open \"Note"}"#,
            r#"{"type":"response.output_text.delta","delta":"pad\"\n"}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":5,"output_tokens":3}}}"#,
        ]),
    );
    assert_eq!(r.unwrap(), "open \"Notepad\"\n");
    assert_eq!(seen.path, "/responses");
    assert_eq!(seen.header("authorization"), Some("Bearer sk-test-openai"));
    let b: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
    assert_eq!(b["model"], "gpt-test");
    assert_eq!(b["stream"], true);

    // Anthropic Messages API.
    let (r, seen) = run(
        "anthropic",
        "anthropic:claude-test",
        200,
        "text/event-stream",
        sse(&[
            r#"{"type":"message_start","message":{"usage":{"input_tokens":7}}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"press "}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ctrl+s\n"}}"#,
            r#"{"type":"message_stop"}"#,
        ]),
    );
    assert_eq!(r.unwrap(), "press ctrl+s\n");
    assert_eq!(seen.path, "/messages");
    assert_eq!(seen.header("x-api-key"), Some("sk-ant-test"));
    assert!(seen.header("anthropic-version").is_some());
    let b: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
    assert_eq!(b["system"].as_str().map(|s| s.contains("sys")), Some(true));

    // Anthropic error event in the stream.
    let (r, _) = run(
        "anthropic",
        "anthropic:claude-test",
        200,
        "text/event-stream",
        sse(&[r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#]),
    );
    assert!(r.unwrap_err().contains("overloaded_error"));

    // Gemini streamGenerateContent.
    let (r, seen) = run(
        "gemini",
        "gemini:gemini-test",
        200,
        "text/event-stream",
        sse(&[
            r#"{"candidates":[{"content":{"parts":[{"text":"thinking","thought":true},{"text":"scroll 500 400 0 300\n"}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"text":"done"}]}}],"usageMetadata":{"promptTokenCount":9,"candidatesTokenCount":2}}"#,
        ]),
    );
    assert_eq!(r.unwrap(), "scroll 500 400 0 300\ndone");
    assert!(
        seen.path
            .starts_with("/models/gemini-test:streamGenerateContent"),
        "{}",
        seen.path
    );
    assert_eq!(seen.header("x-goog-api-key"), Some("AIza-test"));

    // OpenRouter (OpenAI-compatible chat completions).
    let (r, seen) = run(
        "openrouter",
        "openrouter:vendor/model-test",
        200,
        "text/event-stream",
        sse(&[
            r#"{"choices":[{"delta":{"content":"type \"hi\""}}]}"#,
            r#"{"choices":[{"delta":{"content":"\n"},"finish_reason":"stop"}]}"#,
            "[DONE]",
        ]),
    );
    assert_eq!(r.unwrap(), "type \"hi\"\n");
    assert_eq!(seen.path, "/chat/completions");
    assert_eq!(seen.header("authorization"), Some("Bearer sk-or-test"));

    // A local server (Ollama) needs no key.
    let (r, seen) = run(
        "ollama",
        "ollama:llava",
        200,
        "text/event-stream",
        sse(&[
            r#"{"choices":[{"delta":{"content":"wait 500"}}]}"#,
            "[DONE]",
        ]),
    );
    assert_eq!(r.unwrap(), "wait 500");
    assert_eq!(seen.header("authorization"), None);

    // HTTP errors come back as errors, without the key.
    let (r, _) = run(
        "openai",
        "openai:gpt-test",
        401,
        "application/json",
        r#"{"error":{"message":"bad key sk-test-openai"}}"#.into(),
    );
    let e = r.unwrap_err();
    assert!(e.contains("401"), "{e}");
    assert!(!e.contains("sk-test-openai"), "key leaked: {e}");

    // Speech to text, OpenAI style multipart.
    let (base, rx) = stub(
        200,
        "application/json",
        r#"{"text":" open notepad "}"#.into(),
    );
    unsafe { std::env::set_var("OPENDIVE_OPENAI_BASE_URL", &base) };
    let stt = opendive::audio::get_stt("openai:whisper-test", &Config::default()).unwrap();
    let text = stt.transcribe(&vec![0i16; 1600]).unwrap();
    unsafe { std::env::remove_var("OPENDIVE_OPENAI_BASE_URL") };
    assert_eq!(text, "open notepad");
    let seen = rx.recv().unwrap();
    assert_eq!(seen.path, "/audio/transcriptions");
    assert!(
        seen.header("content-type")
            .unwrap()
            .starts_with("multipart/form-data; boundary=")
    );
    assert!(seen.body.contains("whisper-test") && seen.body.contains("RIFF"));

    // Speech to text, Gemini.
    let (base, rx) = stub(
        200,
        "application/json",
        r#"{"candidates":[{"content":{"parts":[{"text":"scroll down"}]}}]}"#.into(),
    );
    unsafe { std::env::set_var("OPENDIVE_GEMINI_BASE_URL", &base) };
    let stt = opendive::audio::get_stt("gemini:gemini-test", &Config::default()).unwrap();
    let text = stt.transcribe(&vec![0i16; 1600]).unwrap();
    unsafe { std::env::remove_var("OPENDIVE_GEMINI_BASE_URL") };
    assert_eq!(text, "scroll down");
    assert_eq!(
        rx.recv().unwrap().path,
        "/models/gemini-test:generateContent"
    );
}
