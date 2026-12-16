//! Live mode: hands-free. The microphone is always listening; an energy voice
//! detector cuts utterances, speech to text turns each into a request, and
//! requests addressed to OpenDive run (instant commands first, then the
//! planner). Speaking while a task runs interrupts it.
//!
//! The Mac app can also run a realtime speech model (Gemini Live, OpenAI
//! Realtime). This build does live mode with the pipeline above instead.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use crate::audio::{EnergyVad, Stt, VadEvent};
use crate::brain::{Agent, Signals, Ui};
use crate::computer::Computer;
use crate::config::Config;
use crate::decide::{Decider, LocalDecider, addressed_to_agent};
use crate::providers::Provider;

/// What to do with one transcript.
#[derive(Debug, Clone, PartialEq)]
pub enum Heard {
    Ignore,
    Stop,
    Request(String),
}

const STOP_WORDS: &[&str] = &[
    "stop",
    "opendive stop",
    "stop opendive",
    "open dive stop",
    "stop open dive",
    "cancel",
    "never mind",
    "nevermind",
];
/// Ways speech to text writes the wake word, longest first.
const WAKE: &[&str] = &["hey opendive", "hey open dive", "opendive", "open dive"];

pub fn classify(text: &str, wake_word: bool) -> Heard {
    let t = text.trim().trim_end_matches(['.', '!', '?']).trim();
    if t.is_empty() {
        return Heard::Ignore;
    }
    let lower = t.to_lowercase();
    if STOP_WORDS.contains(&lower.as_str()) {
        return Heard::Stop;
    }
    let named = WAKE.iter().any(|w| lower.starts_with(w));
    if wake_word && !named {
        return Heard::Ignore;
    }
    if !named {
        // Without a wake word, only what reads as a request runs.
        let p = LocalDecider
            .decide(&[addressed_to_agent()], t, &[])
            .ok()
            .and_then(|a| a[0].probability)
            .unwrap_or(0.0);
        if p < 0.5 {
            return Heard::Ignore;
        }
    }
    let mut req = t.to_string();
    for w in WAKE {
        if req.to_lowercase().starts_with(w) {
            req = req[w.len()..].to_string();
            break;
        }
    }
    let req = req.trim_start_matches([',', ' ', ':']).trim().to_string();
    if req.is_empty() {
        Heard::Ignore
    } else {
        Heard::Request(req)
    }
}

/// Runs until `signals.stop` is set by the caller and `chunks` closes.
/// `chunks` carries 16 kHz mono PCM16 in short pieces (about 20 ms).
#[allow(clippy::too_many_arguments)]
pub fn run_live(
    cfg: Config,
    chunks: Receiver<Vec<i16>>,
    stt: Box<dyn Stt>,
    provider: Arc<dyn Provider>,
    decider: Option<Arc<dyn Decider>>,
    computer: &mut dyn Computer,
    ui: Arc<dyn Ui>,
    quit: Signals,
) {
    let mut vad = EnergyVad::new(cfg.live_silence_ms);
    let task_signals = Signals::default();
    ui.print(&format!(
        "Live mode: listening ({}). {}",
        cfg.mode.name(),
        if cfg.live_wake_word {
            "Start with \"OpenDive\"."
        } else {
            "Just say what you want."
        }
    ));
    // Open the planner's (and speech to text's) connection before the first words.
    crate::providers::warm(&cfg);
    let mut agent = Agent::new(
        cfg.clone(),
        provider,
        decider,
        computer,
        ui.clone(),
        task_signals.clone(),
    );
    loop {
        if quit.stopped() {
            break;
        }
        let pcm = match chunks.recv_timeout(Duration::from_millis(200)) {
            Ok(p) => p,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        for ev in vad.feed(&pcm) {
            let utterance = match ev {
                // Speech began: warm the connections while the person talks
                // (at most once per host every 20 s).
                VadEvent::Start => {
                    crate::providers::warm(&cfg);
                    continue;
                }
                VadEvent::End(u) => u,
            };
            if utterance.len() < 4000 {
                continue; // under a quarter second: a click or a cough
            }
            let text = match stt.transcribe(&utterance) {
                Ok(t) => t,
                Err(e) => {
                    ui.print(&format!("speech to text failed: {e}"));
                    continue;
                }
            };
            ui.print(&format!("heard: {text}"));
            match classify(&text, cfg.live_wake_word) {
                Heard::Ignore => {}
                Heard::Stop => ui.say("Stopped."),
                Heard::Request(req) => {
                    task_signals.reset();
                    agent.transcript.push(req.clone());
                    // Words spoken while it runs are not queued: the run is synchronous
                    // and the microphone is read again afterwards. Esc twice stops it.
                    let r = agent.run(&req);
                    agent.tasks = crate::tasks::TaskStore::memory();
                    let msg = match r.status.as_str() {
                        "done" | "asked" => r.summary.clone(),
                        "stopped" => "Stopped.".into(),
                        s => format!(
                            "I could not finish ({s}). {}",
                            r.error.clone().unwrap_or_default()
                        ),
                    };
                    if r.status != "asked" && !msg.is_empty() {
                        ui.say(&msg);
                    }
                    // Drop audio that piled up while the task ran.
                    while chunks.try_recv().is_ok() {}
                    vad = EnergyVad::new(cfg.live_silence_ms);
                }
            }
        }
        if task_signals.interrupted.load(Ordering::SeqCst) {
            task_signals.interrupted.store(false, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies() {
        assert_eq!(
            classify("OpenDive, open notepad.", true),
            Heard::Request("open notepad".into())
        );
        assert_eq!(
            classify("hey open dive scroll down", true),
            Heard::Request("scroll down".into())
        );
        assert_eq!(classify("open notepad", true), Heard::Ignore);
        assert_eq!(
            classify("open notepad", false),
            Heard::Request("open notepad".into())
        );
        assert_eq!(classify("I had lunch", false), Heard::Ignore);
        assert_eq!(classify("Stop.", true), Heard::Stop);
        assert_eq!(classify("", false), Heard::Ignore);
    }
}
