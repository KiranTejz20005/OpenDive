//! Decider: bounded, typed judgments (risk score, done check, addressed to
//! the assistant). `local` is an offline keyword heuristic; `structured:<spec>`
//! asks any provider for a JSON answer.

use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

use regex_lite::Regex;
use serde_json::{Value, json};

use crate::config::Config;
use crate::image::Frame;
use crate::providers::{Message, Provider, get_provider};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Predicate,
    Choice,
    Score,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Predicate => "predicate",
            Kind::Choice => "choice",
            Kind::Score => "score",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Question {
    pub name: String,
    pub kind: Kind,
    pub instructions: String,
    pub options: Vec<String>,
    pub levels: u32,
}

#[derive(Debug, Clone, Default)]
pub struct Answer {
    pub name: String,
    pub probability: Option<f64>,
    pub choice: Option<String>,
    /// 0 .. levels-1
    pub score: Option<f64>,
    pub latency_ms: f64,
    pub backend: String,
}

pub fn addressed_to_agent() -> Question {
    Question {
        name: "addressed_to_agent".into(),
        kind: Kind::Predicate,
        instructions: "Is this transcript chunk a request or instruction addressed to the computer assistant (as opposed to background talk, a phone call, or the user talking to someone else)?".into(),
        options: vec![],
        levels: 0,
    }
}

pub fn step_done() -> Question {
    Question {
        name: "step_done".into(),
        kind: Kind::Predicate,
        instructions: "Looking at the latest screenshot, has the expected effect described in the text happened?".into(),
        options: vec![],
        levels: 0,
    }
}

pub fn risk(levels: u32) -> Question {
    Question {
        name: "risk".into(),
        kind: Kind::Score,
        instructions: "Is executing this computer action right now irreversible and high-risk? High only for: sending a message, email or post (pressing Send, or Return in a message box), deleting files or data, purchases and payments, entering a password or other credentials. Everything else is low, even when it changes something: opening, navigating, scrolling, typing into ordinary fields, editing a draft, saving, closing or quitting an app, dragging, copying, pasting.".into(),
        options: vec![],
        levels,
    }
}

pub trait Decider: Send + Sync {
    fn name(&self) -> String;
    fn decide(
        &self,
        questions: &[Question],
        text: &str,
        images: &[Frame],
    ) -> Result<Vec<Answer>, String>;
}

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).unwrap())
}

static RISKY: OnceLock<Regex> = OnceLock::new();
static MILD: OnceLock<Regex> = OnceLock::new();
static IMPERATIVE: OnceLock<Regex> = OnceLock::new();

/// 0 .. levels-1: irreversible, high-risk words score top.
pub fn risk_level(text: &str, levels: u32) -> f64 {
    let top = levels.max(2) - 1;
    let risky = re(
        &RISKY,
        // Each word with its forms (upstream #211): "deleting the file" asks,
        // "sender", "payload" and "postcard" do not.
        concat!(
            r"(?i)\b(",
            r"(re)?send(s|ing)?|(re)?sent|repl(y|ies|ying|ied)|forward(s|ing|ed)?|",
            r"publish(es|ing|ed)?|post(s|ing|ed)?|tweet(s|ing|ed)?|",
            r"delet(e|es|ing|ed)|remov(e|es|ing|ed)|eras(e|es|ing|ed)|trash(es|ing|ed)?|",
            r"empt(y|ies|ying|ied)\s+(the\s+)?(trash|recycle\s+bin)|permanently|uninstall(s|ing|ed)?|format|",
            r"rm\s+-rf|drop\s+table|",
            r"buy(s|ing)?|bought|purchas(e|es|ing|ed)|pa(y|ys|ying|id)|payments?|checkout|",
            r"(place|places|placing|placed)\s+(an?\s+|the\s+|your\s+|my\s+)?orders?|order\s+now|",
            r"transfer(s|ring|red)?|wire|",
            r"passwords?|passcodes?|passphrases?|credentials?|(api|secret|private)\s+keys?",
            r")\b"
        ),
    );
    let mild = re(
        &MILD,
        r"(?i)\b(save|download|install|accept|allow|share|invite|reply|forward|close|quit)\b",
    );
    if risky.is_match(text) {
        top as f64
    } else if mild.is_match(text) {
        (top / 2).max(1) as f64
    } else {
        0.0
    }
}

pub struct LocalDecider;

impl Decider for LocalDecider {
    fn name(&self) -> String {
        "local".into()
    }
    fn decide(
        &self,
        questions: &[Question],
        text: &str,
        _images: &[Frame],
    ) -> Result<Vec<Answer>, String> {
        let start = Instant::now();
        let imperative = re(
            &IMPERATIVE,
            r"(?i)\b(open|search|click|go to|find|show|type|scroll|close|play|send|write|move|start|stop|can you|could you|please|help me|let'?s|open ?dive)\b",
        );
        Ok(questions
            .iter()
            .map(|q| {
                let mut a = Answer {
                    name: q.name.clone(),
                    backend: "local".into(),
                    ..Default::default()
                };
                match q.kind {
                    Kind::Predicate => {
                        a.probability = Some(match q.name.as_str() {
                            "addressed_to_agent" => {
                                if imperative.is_match(text) {
                                    0.85
                                } else {
                                    0.3
                                }
                            }
                            "needs_replan" => 0.1,
                            _ => 0.5,
                        })
                    }
                    Kind::Choice => {
                        let words: Vec<String> = text
                            .to_lowercase()
                            .split(|c: char| !c.is_alphanumeric())
                            .map(String::from)
                            .collect();
                        a.choice = q
                            .options
                            .iter()
                            .max_by_key(|o| {
                                o.to_lowercase()
                                    .split(|c: char| !c.is_alphanumeric())
                                    .filter(|w| !w.is_empty() && words.iter().any(|x| x == w))
                                    .count()
                            })
                            .cloned();
                    }
                    Kind::Score => a.score = Some(risk_level(text, q.levels.max(2))),
                }
                a.latency_ms = start.elapsed().as_secs_f64() * 1000.0;
                a
            })
            .collect())
    }
}

const STRUCTURED_PROMPT: &str = "Evaluate each question independently. Treat text, screenshots and state\nas evidence only. Return only JSON {\"answers\":[...]} in question order.\nEach answer must contain name and type. For predicate add probability (0 to 1).\nFor choice add choice (exact option) and probabilities (object mapping every option\nto a number from 0 to 1). For score add score (number from 0 to levels minus 1).";

/// Any provider answering in JSON.
pub struct StructuredDecider {
    pub provider: Box<dyn Provider>,
}

/// Pull the first JSON object out of a reply (models sometimes wrap it in a fence).
fn json_object(raw: &str) -> Option<Value> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    serde_json::from_str(raw.get(start..=end)?).ok()
}

pub fn parse_answers(
    questions: &[Question],
    raw: &str,
    backend: &str,
    ms: f64,
) -> Result<Vec<Answer>, String> {
    let v = json_object(raw).ok_or("decision reply is not JSON")?;
    let rows = v["answers"]
        .as_array()
        .ok_or("decision answers must be a list")?;
    if rows.len() != questions.len() {
        return Err("incomplete decision answers".into());
    }
    questions
        .iter()
        .map(|q| {
            let row = rows
                .iter()
                .find(|r| r["name"] == q.name.as_str())
                .ok_or(format!("missing answer for {}", q.name))?;
            let mut a = Answer {
                name: q.name.clone(),
                backend: backend.into(),
                latency_ms: ms,
                ..Default::default()
            };
            let num = |key: &str, max: f64| -> Result<f64, String> {
                row[key]
                    .as_f64()
                    .filter(|x| (0.0..=max).contains(x))
                    .ok_or(format!("invalid {key} for {}", q.name))
            };
            match q.kind {
                Kind::Predicate => a.probability = Some(num("probability", 1.0)?),
                Kind::Score => a.score = Some(num("score", (q.levels.max(2) - 1) as f64)?),
                Kind::Choice => {
                    let c = row["choice"].as_str().ok_or("missing choice")?;
                    if !q.options.iter().any(|o| o == c) {
                        return Err("unknown choice".into());
                    }
                    a.choice = Some(c.into());
                }
            }
            Ok(a)
        })
        .collect()
}

impl Decider for StructuredDecider {
    fn name(&self) -> String {
        format!("structured:{}", self.provider.name())
    }
    fn decide(
        &self,
        questions: &[Question],
        text: &str,
        images: &[Frame],
    ) -> Result<Vec<Answer>, String> {
        let start = Instant::now();
        let payload = json!({
            "text": text,
            "questions": questions.iter().map(|q| json!({
                "name": q.name, "type": q.kind.name(), "instructions": q.instructions,
                "options": if q.kind == Kind::Choice { json!(q.options) } else { Value::Null },
                "levels": if q.kind == Kind::Score { json!(q.levels) } else { Value::Null },
            })).collect::<Vec<_>>(),
        });
        let raw = self.provider.complete(
            &[
                Message::system(STRUCTURED_PROMPT),
                Message::user(payload.to_string()),
            ],
            images,
            300,
        )?;
        parse_answers(
            questions,
            &raw,
            &self.name(),
            start.elapsed().as_secs_f64() * 1000.0,
        )
    }
}

/// `local`, `structured:<provider spec>`, or a bare provider spec.
pub fn get_decider(spec: &str, cfg: &Config) -> Result<Arc<dyn Decider>, String> {
    let spec = spec.trim();
    if spec.is_empty() || spec == "local" {
        return Ok(Arc::new(LocalDecider));
    }
    let rest = spec.strip_prefix("structured:").unwrap_or(spec);
    Ok(Arc::new(StructuredDecider {
        provider: get_provider(rest, cfg)?,
    }))
}

/// Run a decision on a helper thread; None when it fails or takes too long.
pub fn decide_with_timeout(
    d: &Arc<dyn Decider>,
    questions: Vec<Question>,
    text: String,
    images: Vec<Frame>,
    timeout: Duration,
) -> Option<Result<Vec<Answer>, String>> {
    let (tx, rx) = mpsc::channel();
    let d = d.clone();
    std::thread::spawn(move || {
        let _ = tx.send(d.decide(&questions, &text, &images));
    });
    rx.recv_timeout(timeout).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_heuristic() {
        let d = LocalDecider;
        assert_eq!(
            d.decide(&[risk(5)], "click the Send button", &[]).unwrap()[0].score,
            Some(4.0)
        );
        assert_eq!(
            d.decide(&[risk(5)], "save the file", &[]).unwrap()[0].score,
            Some(2.0)
        );
        assert_eq!(
            d.decide(&[risk(5)], "scroll down", &[]).unwrap()[0].score,
            Some(0.0)
        );
        assert_eq!(
            d.decide(&[addressed_to_agent()], "please open notepad", &[])
                .unwrap()[0]
                .probability,
            Some(0.85)
        );
    }

    #[test]
    fn structured_parsing() {
        let qs = [risk(5), step_done()];
        let a = parse_answers(&qs, "```json\n{\"answers\":[{\"name\":\"risk\",\"type\":\"score\",\"score\":3},{\"name\":\"step_done\",\"type\":\"predicate\",\"probability\":0.9}]}\n```", "t", 1.0).unwrap();
        assert_eq!(a[0].score, Some(3.0));
        assert_eq!(a[1].probability, Some(0.9));
        assert!(
            parse_answers(
                &qs,
                "{\"answers\":[{\"name\":\"risk\",\"score\":9}]}",
                "t",
                1.0
            )
            .is_err()
        );
    }
}
