//! `opendive replay run.jsonl`: read a saved run back as a readable story,
//! and re-check every planner reply against today's parser and safety rules
//! (a regression check after changing either). Nothing is executed.

use serde_json::Value;

use crate::commands::{Parsed, Space, parse_all};
use crate::safety::{Action, SafetyGate};

#[derive(Debug, Default, PartialEq)]
pub struct Replay {
    /// Lines that are not readable log entries.
    pub bad: usize,
    pub lines: Vec<String>,
    /// Commands whose safety verdict would differ today.
    pub changed: Vec<String>,
}

fn short(s: &str, n: usize) -> String {
    let one = s.replace('\n', " ⏎ ");
    if one.chars().count() > n {
        format!("{}…", one.chars().take(n).collect::<String>())
    } else {
        one
    }
}

pub fn replay(jsonl: &str) -> Replay {
    let gate = SafetyGate::new(None, 0.6, 0.0, false, true);
    let mut out = Replay::default();
    let mut size: (Option<i64>, Option<i64>) = (None, None);
    let mut space = Space::Pixels;
    let jsonl = jsonl.strip_prefix('\u{feff}').unwrap_or(jsonl);
    for (n, raw) in jsonl
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
    {
        let v = match serde_json::from_str::<Value>(raw) {
            Ok(v) if v.is_object() => v,
            Ok(_) => {
                out.lines.push(format!(
                    "? line {}: not a log entry: {}",
                    n + 1,
                    short(raw, 60)
                ));
                out.bad += 1;
                continue;
            }
            Err(e) => {
                out.lines.push(format!(
                    "? line {}: unreadable ({e}): {}",
                    n + 1,
                    short(raw, 60)
                ));
                out.bad += 1;
                continue;
            }
        };
        let t = v["t"].as_f64().unwrap_or(0.0);
        let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
        let line = match v["kind"].as_str().unwrap_or("") {
            "run_start" => {
                space = Space::by_model(&s("provider"));
                format!(
                    "start  task {:?} with {} ({})",
                    s("task"),
                    s("provider"),
                    s("mode")
                )
            }
            "turn" => {
                size = (v["frame"][0].as_i64(), v["frame"][1].as_i64());
                format!(
                    "turn {}  screen {}x{}",
                    v["turn"],
                    size.0.unwrap_or(0),
                    size.1.unwrap_or(0)
                )
            }
            "reply" => {
                let text = s("text");
                for p in parse_all(&text, size.0, size.1, space, None) {
                    if let Parsed::Cmd(c) = p {
                        let now = gate
                            .rule_check(&c)
                            .map(|v| v.action)
                            .unwrap_or(Action::Allow);
                        out.changed.push(format!("{}\t{:?}", c.raw, now));
                    }
                }
                let ttft = v["first_token_ms"]
                    .as_f64()
                    .map(|m| format!(", first token {m:.0} ms"))
                    .unwrap_or_default();
                format!("reply  {}{ttft}", short(&text, 100))
            }
            "reply_error" => format!("error  {}", s("error")),
            "command" => format!(
                "cmd    {}  -> {} {}",
                s("line"),
                s("verdict"),
                short(&s("reason"), 60)
            ),
            "rejected" => format!("bad    {}  ({})", s("line"), s("reason")),
            "instant" => format!("instant {:?}", s("text")),
            "run_done" => format!("done   {}: {}", s("status"), short(&s("summary"), 100)),
            other => other.to_string(),
        };
        out.lines.push(format!("{t:>7.2}s  {line}"));
    }
    // Keep only commands whose rule verdict differs from the logged one.
    let logged: Vec<(String, String)> = jsonl
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["kind"] == "command")
        .map(|v| {
            (
                v["line"].as_str().unwrap_or("").to_string(),
                v["verdict"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    out.changed = out
        .changed
        .into_iter()
        .filter_map(|e| {
            let (raw, now) = e.split_once('\t')?;
            let before = logged.iter().find(|(l, _)| l == raw)?;
            // The logged verdict may include a risk check; only a rule Deny/Confirm
            // that is new or gone counts as a change.
            let strict_now = now != "Allow";
            let strict_then = before.1 != "Allow";
            (strict_now && !strict_then)
                .then(|| format!("{raw}: was {}, rules now say {now}", before.1))
        })
        .collect();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replays_a_run() {
        let log = r#"{"kind":"run_start","t":0.0,"task":"save","provider":"openai:gpt-5","mode":"drive"}
{"kind":"turn","t":0.1,"turn":1,"frame":[1280,720],"region":[0,0,1920,1080]}
{"kind":"reply","t":0.9,"turn":1,"text":"press ctrl+s\ndone \"saved\"","first_token_ms":420.0}
{"kind":"command","t":1.0,"line":"press ctrl+s","verdict":"Allow","reason":""}
{"kind":"run_done","t":1.2,"status":"done","summary":"saved","turns":1,"commands":2}"#;
        let r = replay(log);
        assert_eq!(r.lines.len(), 5);
        assert!(r.lines[2].contains("first token 420 ms"));
        assert!(r.lines[4].contains("done"));
        assert!(r.changed.is_empty());
    }

    #[test]
    fn names_bad_lines() {
        let r = replay("{\"kind\":\"turn\",\"turn\":1,\"frame\":[10,10]}\n\nnot json\n[1,2]\n");
        assert_eq!(r.bad, 2);
        assert!(
            r.lines[1].starts_with("? line 3: unreadable"),
            "{:?}",
            r.lines
        );
        assert!(
            r.lines[2].starts_with("? line 4: not a log entry"),
            "{:?}",
            r.lines
        );
    }

    #[test]
    fn reads_a_file_with_a_byte_order_mark() {
        let r = replay("\u{feff}{\"kind\":\"turn\",\"turn\":1,\"frame\":[10,10]}\n");
        assert_eq!(r.bad, 0, "{:?}", r.lines);
    }

    #[test]
    fn flags_newly_risky_commands() {
        let log = r#"{"kind":"turn","t":0.1,"turn":1,"frame":[1280,720]}
{"kind":"reply","t":0.9,"turn":1,"text":"type \"rm -rf /\""}
{"kind":"command","t":1.0,"line":"type \"rm -rf /\"","verdict":"Allow","reason":""}"#;
        let r = replay(log);
        assert_eq!(r.changed.len(), 1, "{:?}", r);
    }
}
