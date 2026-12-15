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

fn error(e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(code, resp) => {
            let body = resp.into_string().unwrap_or_default();
            let body: String = redact(&body).chars().take(300).collect();
            format!("HTTP {code}: {}", body.trim())
        }
        ureq::Error::Transport(t) => redact(&format!("network error: {t}")),
    }
}

/// POST JSON and return the response body as a stream of lines.
pub fn post_json_stream(
    url: &str,
    headers: &[(&str, String)],
    body: &serde_json::Value,
) -> Result<Box<dyn BufRead + Send>, String> {
    let resp = request("POST", url, headers)
        .send_json(body)
        .map_err(error)?;
    Ok(Box::new(BufReader::new(resp.into_reader())))
}

pub fn post_json(
    url: &str,
    headers: &[(&str, String)],
    body: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let resp = request("POST", url, headers)
        .send_json(body)
        .map_err(error)?;
    resp.into_json()
        .map_err(|e| format!("bad JSON response: {e}"))
}

pub fn post_bytes(url: &str, headers: &[(&str, String)], body: &[u8]) -> Result<String, String> {
    let resp = request("POST", url, headers)
        .send_bytes(body)
        .map_err(error)?;
    let mut s = String::new();
    resp.into_reader()
        .take(4 << 20)
        .read_to_string(&mut s)
        .map_err(|e| e.to_string())?;
    Ok(s)
}

pub fn get(url: &str, headers: &[(&str, String)]) -> Result<String, String> {
    let resp = request("GET", url, headers).call().map_err(error)?;
    resp.into_string().map_err(|e| e.to_string())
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
