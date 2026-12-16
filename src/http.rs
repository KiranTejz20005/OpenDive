//! Blocking HTTP over ureq. TLS is the operating system's (SChannel on
//! Windows) through native-tls. No vendor SDKs; every adapter is a thin client.

use std::io::{BufRead, BufReader, Read};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::config::redact;

fn build(env_proxy: bool) -> ureq::Agent {
    let mut b = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(90))
        .user_agent(concat!("opendive/", env!("CARGO_PKG_VERSION")))
        .try_proxy_from_env(env_proxy);
    if let Ok(tls) = native_tls::TlsConnector::new() {
        b = b.tls_connector(Arc::new(tls));
    }
    b.build()
}

/// True for a URL on this computer (localhost, 127.x, [::1]).
pub fn is_loopback(url: &str) -> bool {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let host = if let Some(r) = rest.strip_prefix('[') {
        r.split(']').next().unwrap_or("")
    } else {
        rest.split(['/', ':']).next().unwrap_or("")
    };
    let host = host.to_ascii_lowercase();
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Remote services go through the system's HTTPS_PROXY / HTTP_PROXY when one
/// is set; a model server on this computer never does (upstream #79), so a
/// corporate proxy cannot break or see local models.
fn agent(url: &str) -> &'static ureq::Agent {
    static REMOTE: OnceLock<ureq::Agent> = OnceLock::new();
    static LOCAL: OnceLock<ureq::Agent> = OnceLock::new();
    if is_loopback(url) {
        LOCAL.get_or_init(|| build(false))
    } else {
        REMOTE.get_or_init(|| build(true))
    }
}

fn request(method: &str, url: &str, headers: &[(&str, String)]) -> ureq::Request {
    let mut r = agent(url).request(method, url);
    for (k, v) in headers {
        r = r.set(k, v);
    }
    r
}

/// The host a URL talks to (`api.openai.com`, `localhost:8000`), without
/// scheme, user, password, path or query: safe to show in an error.
pub fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or("");
    host.to_ascii_lowercase()
}

/// Every URL in `text` cut to scheme://host, with "/…" when it had a path
/// or query: a path or query that carries a key never shows in an error.
pub fn url_origins(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("://") {
        // The scheme: letters, digits, + . - right before "://".
        let start = rest[..i]
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || "+.-".contains(c)))
            .map(|j| j + 1)
            .unwrap_or(0);
        let tail = &rest[i + 3..];
        let end = tail
            .find(|c: char| c.is_whitespace() || "'\"<>()".contains(c))
            .unwrap_or(tail.len());
        let url = &tail[..end];
        out.push_str(&rest[..start]);
        if start == i {
            out.push_str("://"); // no scheme: not a URL
        } else {
            let host = host_of(url);
            out.push_str(&rest[start..i]);
            out.push_str("://");
            out.push_str(&host);
            let authority = url.split(['/', '?', '#']).next().unwrap_or("");
            if url.len() > authority.len() && !url[authority.len()..].trim_matches('/').is_empty() {
                out.push_str("/…");
            }
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// One line that says what failed and with which host, keys scrubbed.
fn error(url: &str, e: ureq::Error) -> String {
    let host = host_of(url);
    let text = match e {
        ureq::Error::Status(code, resp) => {
            let body = resp.into_string().unwrap_or_default();
            let body: String = redact(&body).chars().take(300).collect();
            format!("HTTP {code} from {host}: {}", body.trim())
        }
        ureq::Error::Transport(t) => {
            let detail = redact(&t.to_string());
            if detail.contains(&host) {
                format!("network error: {detail}")
            } else {
                format!("network error ({host}): {detail}")
            }
        }
    };
    url_origins(&redact(&text))
}

/// The status and body of an [`error`] text: `HTTP 404 from host: body`
/// (or the older `HTTP 404: body`). None for a network error.
pub fn split_status(e: &str) -> Option<(u16, &str)> {
    let rest = e.strip_prefix("HTTP ")?;
    let digits = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let code = rest[..digits].parse::<u16>().ok()?;
    let mut after = &rest[digits..];
    if let Some(from) = after.strip_prefix(" from ") {
        // The host has no spaces and never ends in ':' (a port is digits).
        let end = from.find(char::is_whitespace).unwrap_or(from.len());
        let token = &from[..end];
        let colon = token.rfind(':').filter(|i| *i + 1 == token.len())?;
        after = &from[colon..];
    }
    let body = after.strip_prefix(':').unwrap_or(after);
    Some((code, body.trim()))
}

/// POST JSON and return the response body as a stream of lines.
pub fn post_json_stream(
    url: &str,
    headers: &[(&str, String)],
    body: &serde_json::Value,
) -> Result<Box<dyn BufRead + Send>, String> {
    let resp = request("POST", url, headers)
        .send_json(body)
        .map_err(|e| error(url, e))?;
    Ok(Box::new(BufReader::new(resp.into_reader())))
}

pub fn post_json(
    url: &str,
    headers: &[(&str, String)],
    body: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let resp = request("POST", url, headers)
        .send_json(body)
        .map_err(|e| error(url, e))?;
    resp.into_json()
        .map_err(|e| format!("bad JSON response: {e}"))
}

pub fn post_bytes(url: &str, headers: &[(&str, String)], body: &[u8]) -> Result<String, String> {
    let resp = request("POST", url, headers)
        .send_bytes(body)
        .map_err(|e| error(url, e))?;
    let mut s = String::new();
    resp.into_reader()
        .take(4 << 20)
        .read_to_string(&mut s)
        .map_err(|e| e.to_string())?;
    Ok(s)
}

pub fn get(url: &str, headers: &[(&str, String)]) -> Result<String, String> {
    let resp = request("GET", url, headers)
        .call()
        .map_err(|e| error(url, e))?;
    resp.into_string().map_err(|e| e.to_string())
}

/// Read the rest of a response whose events are all in, on a helper thread.
/// ureq puts a connection back in its pool only once the body was read to
/// the end; a stream left with its last bytes (the closing `[DONE]` or the
/// final empty chunk) unread is dropped, and the next request pays a new TCP
/// and TLS handshake. At most 1 MiB is read; past that the connection is
/// dropped as before.
pub fn finish_in_background(mut reader: Box<dyn BufRead + Send>) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        let mut total = 0usize;
        while let Ok(n) = reader.read(&mut buf) {
            total += n;
            if n == 0 || total > 1 << 20 {
                break;
            }
        }
    });
}

/// A cheap GET that opens the connection a later request will reuse (DNS,
/// TCP, TLS, the proxy's CONNECT). The body is read to the end so the
/// connection goes back to the pool. The status says nothing useful here: a
/// 401 or 404 still leaves a warm connection. Errors carry no key.
pub fn warm(url: &str, headers: &[(&str, String)], timeout: Duration) -> Result<u16, String> {
    let mut r = request("GET", url, headers).timeout(timeout);
    r = r.set("Accept", "application/json");
    match r.call() {
        Ok(resp) => {
            let code = resp.status();
            let mut sink = Vec::new();
            let _ = resp.into_reader().take(4 << 20).read_to_end(&mut sink);
            Ok(code)
        }
        Err(ureq::Error::Status(code, resp)) => {
            let mut sink = Vec::new();
            let _ = resp.into_reader().take(1 << 20).read_to_end(&mut sink);
            Ok(code)
        }
        Err(e) => Err(error(url, e)),
    }
}

/// Read Server-Sent Events: calls `on_data` with each event's data. Return
/// `Ok(false)` from it to stop reading.
pub fn sse(
    reader: &mut dyn BufRead,
    on_data: &mut dyn FnMut(&str) -> Result<bool, String>,
) -> Result<(), String> {
    let mut data = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| format!("stream read: {e}"))?;
        let l = line.trim_end_matches(['\r', '\n']);
        if n == 0 || l.is_empty() {
            if !data.is_empty() {
                let d = std::mem::take(&mut data);
                if !on_data(&d)? {
                    return Ok(());
                }
            }
            if n == 0 {
                return Ok(());
            }
            continue;
        }
        if let Some(v) = l.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(v.strip_prefix(' ').unwrap_or(v));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_name_the_host_and_hide_paths() {
        assert_eq!(
            host_of("https://user:pw@api.example.com/v1/x?key=1"),
            "api.example.com"
        );
        assert_eq!(host_of("http://localhost:8000/v1"), "localhost:8000");
        assert_eq!(
            url_origins("failed (https://api.example.com/v1/models?key=abc) refused"),
            "failed (https://api.example.com/…) refused"
        );
        assert_eq!(
            url_origins("see https://example.com/ now"),
            "see https://example.com now"
        );
        assert_eq!(url_origins("no url :// here"), "no url :// here");
        let e = error(
            "https://api.example.com/v1/chat",
            ureq::Error::Status(
                401,
                ureq::Response::new(401, "Unauthorized", "bad key").unwrap(),
            ),
        );
        assert_eq!(e, "HTTP 401 from api.example.com: bad key");
        assert_eq!(split_status(&e), Some((401, "bad key")));
        assert_eq!(
            split_status("HTTP 500 from localhost:8000:"),
            Some((500, ""))
        );
        assert_eq!(
            split_status("HTTP 400 from localhost:8000: {\"error\": \"x: y\"}"),
            Some((400, "{\"error\": \"x: y\"}"))
        );
        assert_eq!(split_status("HTTP 404: nope"), Some((404, "nope")));
        assert_eq!(split_status("network error: refused"), None);
    }

    /// A keep-alive server on this computer that streams chunked SSE and
    /// counts the connections it accepts.
    fn sse_server() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::Write;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let conns = Arc::new(AtomicUsize::new(0));
        let c = conns.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(s) = s else { break };
                c.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    let mut r = BufReader::new(s.try_clone().unwrap());
                    let mut w = s;
                    loop {
                        let mut line = String::new();
                        if r.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        let mut len = 0usize;
                        loop {
                            let mut h = String::new();
                            r.read_line(&mut h).unwrap();
                            let h = h.trim_end();
                            if h.is_empty() {
                                break;
                            }
                            if let Some((k, v)) = h.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                len = v.trim().parse().unwrap_or(0);
                            }
                        }
                        let mut b = vec![0u8; len];
                        r.read_exact(&mut b).unwrap();
                        let mut out = String::from(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
                        );
                        for ev in ["data: {\"a\":1}\n\n", "data: [DONE]\n\n"] {
                            out.push_str(&format!("{:x}\r\n{ev}\r\n", ev.len()));
                        }
                        out.push_str("0\r\n\r\n");
                        if w.write_all(out.as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (format!("http://127.0.0.1:{port}"), conns)
    }

    fn stream_once(url: &str, finish: bool) {
        let mut r = post_json_stream(url, &[], &serde_json::json!({})).unwrap();
        sse(&mut *r, &mut |d| Ok(d != "[DONE]")).unwrap();
        if finish {
            finish_in_background(r);
        }
    }

    #[test]
    fn a_finished_stream_leaves_its_connection_for_the_next_request() {
        use std::sync::atomic::Ordering;
        let (base, conns) = sse_server();
        let url = format!("{base}/v1/chat/completions");
        stream_once(&url, true);
        std::thread::sleep(Duration::from_millis(100));
        stream_once(&url, true);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            conns.load(Ordering::SeqCst),
            1,
            "the second request reconnected"
        );
        // Without reading the end, each stream costs a new connection.
        let (base, conns) = sse_server();
        let url = format!("{base}/v1/chat/completions");
        stream_once(&url, false);
        stream_once(&url, false);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(conns.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn warm_opens_a_connection_the_next_request_reuses() {
        use std::sync::atomic::Ordering;
        let (base, conns) = sse_server();
        // The stand-in answers any path with a stream; warm reads it all.
        assert_eq!(
            warm(&format!("{base}/v1/models"), &[], Duration::from_secs(3)),
            Ok(200)
        );
        stream_once(&format!("{base}/v1/chat/completions"), true);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(conns.load(Ordering::SeqCst), 1);
        // Nothing listening: an error, quickly, no panic.
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = dead.local_addr().unwrap().port();
        drop(dead);
        assert!(
            warm(
                &format!("http://127.0.0.1:{port}/v1/models"),
                &[],
                Duration::from_secs(1)
            )
            .is_err()
        );
    }

    #[test]
    fn parses_sse() {
        let text =
            "event: x\ndata: {\"a\":1}\n\ndata: line1\ndata: line2\n\n: comment\ndata: [DONE]\n";
        let mut r = std::io::Cursor::new(text.as_bytes());
        let mut got = Vec::new();
        sse(&mut r, &mut |d| {
            got.push(d.to_string());
            Ok(d != "[DONE]")
        })
        .unwrap();
        assert_eq!(got, vec!["{\"a\":1}", "line1\nline2", "[DONE]"]);
    }
}
