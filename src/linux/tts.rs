//! Spoken replies through speech-dispatcher or espeak-ng.
//!
//! The first of `spd-say`, `espeak-ng` and `espeak` on the PATH speaks; with
//! none of them, replies are only shown. Offline: no text leaves the
//! computer. A new reply cuts off the one still speaking.
//! `OPENDIVE_TTS=off` keeps it quiet.

use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Sender, channel};

use super::audio::on_path;

/// The speakers, best first: speech-dispatcher uses the voice the desktop set up.
pub const SPEAKERS: &[&str] = &["spd-say", "espeak-ng", "espeak"];

/// The speaker to use, given which tools are installed.
pub fn pick_speaker(
    setting: Option<&str>,
    available: impl Fn(&str) -> bool,
) -> Option<&'static str> {
    if matches!(
        setting.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("off" | "0" | "none" | "false")
    ) {
        return None;
    }
    SPEAKERS.iter().copied().find(|t| available(t))
}

/// The command that says `text` with `tool`. `--` keeps text that starts
/// with a dash from being read as an option.
pub fn speak_args(tool: &str, text: &str) -> Vec<String> {
    match tool {
        // Wait so the child lives as long as the speech and can be cut off.
        "spd-say" => vec!["--wait".into(), "--".into(), text.into()],
        _ => vec!["--".into(), text.into()],
    }
}

#[derive(Clone)]
pub struct Voice {
    tx: Sender<Option<String>>,
}

impl Voice {
    pub fn start() -> Self {
        let (tx, rx) = channel::<Option<String>>();
        let setting = std::env::var("OPENDIVE_TTS").ok();
        let tool = pick_speaker(setting.as_deref(), on_path);
        std::thread::Builder::new()
            .name("voice".into())
            .spawn(move || {
                let mut current: Option<Child> = None;
                for text in rx {
                    let Some(tool) = tool else { continue };
                    if let Some(mut c) = current.take() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                    if tool == "spd-say" {
                        // Speech dispatcher queues on its own server: cancel there too.
                        let _ = Command::new(tool)
                            .arg("--cancel")
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                    }
                    let Some(text) = text.filter(|t| !t.trim().is_empty()) else {
                        continue;
                    };
                    current = Command::new(tool)
                        .args(speak_args(tool, &text))
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .ok();
                }
                if let Some(mut c) = current {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            })
            .expect("voice thread");
        Voice { tx }
    }

    pub fn say(&self, text: &str) {
        let _ = self.tx.send(Some(text.to_string()));
    }

    /// Stop speaking.
    pub fn hush(&self) {
        let _ = self.tx.send(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_speech_dispatcher_first_then_espeak() {
        assert_eq!(pick_speaker(None, |_| true), Some("spd-say"));
        assert_eq!(pick_speaker(None, |t| t != "spd-say"), Some("espeak-ng"));
        assert_eq!(pick_speaker(None, |t| t == "espeak"), Some("espeak"));
        assert_eq!(pick_speaker(None, |_| false), None);
        assert_eq!(pick_speaker(Some("off"), |_| true), None);
        assert_eq!(pick_speaker(Some("on"), |_| true), Some("spd-say"));
    }

    #[test]
    fn text_is_never_read_as_options() {
        assert_eq!(speak_args("espeak-ng", "-v hi"), vec!["--", "-v hi"]);
        assert_eq!(
            speak_args("spd-say", "hello"),
            vec!["--wait", "--", "hello"]
        );
    }
}
