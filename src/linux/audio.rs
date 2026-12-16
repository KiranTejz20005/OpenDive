//! The microphone, recorded through PipeWire, PulseAudio or ALSA tools.
//!
//! The first of `pw-record`, `parec` and `arecord` found on the PATH records
//! 16 kHz mono signed 16-bit little-endian PCM to its stdout; a thread reads
//! it in 20 ms chunks and sends them on a channel until stopped. No audio is
//! kept on disk. `OPENDIVE_RECORDER` picks one of the three by name.

use std::ffi::OsStr;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use crate::audio::RATE;

const CHUNK: usize = 320; // samples: 20 ms

/// Where `name` is on the PATH, if it is an executable file there.
pub fn find_on_path(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| {
            p.metadata()
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        })
}

pub fn on_path(name: &str) -> bool {
    find_on_path(name).is_some()
}

/// The arguments that make `tool` write raw 16 kHz mono s16le to stdout.
pub fn recorder_args(tool: &str) -> Option<Vec<String>> {
    let rate = RATE.to_string();
    let a: Vec<String> = match tool {
        "pw-record" => vec![
            "--rate".into(),
            rate,
            "--channels".into(),
            "1".into(),
            "--format".into(),
            "s16".into(),
            "--latency".into(),
            "20ms".into(),
            "-".into(),
        ],
        "parec" => vec![
            "--raw".into(),
            "--format=s16le".into(),
            format!("--rate={rate}"),
            "--channels=1".into(),
            "--latency-msec=20".into(),
        ],
        "arecord" => vec![
            "-q".into(),
            "-t".into(),
            "raw".into(),
            "-f".into(),
            "S16_LE".into(),
            "-r".into(),
            rate,
            "-c".into(),
            "1".into(),
            "--buffer-time=40000".into(),
        ],
        _ => return None,
    };
    Some(a)
}

/// The recorders, best first.
pub const RECORDERS: &[&str] = &["pw-record", "parec", "arecord"];

/// The recorder to use: the one `preferred` names, else the first that
/// `available` says is installed.
pub fn pick_recorder(
    preferred: Option<&str>,
    available: impl Fn(&str) -> bool,
) -> Result<(&'static str, Vec<String>), String> {
    if let Some(p) = preferred.map(str::trim).filter(|p| !p.is_empty()) {
        let Some(&tool) = RECORDERS.iter().find(|t| **t == p) else {
            return Err(format!(
                "OPENDIVE_RECORDER={p} is not one of {}",
                RECORDERS.join(", ")
            ));
        };
        if !available(tool) {
            return Err(format!(
                "OPENDIVE_RECORDER names {tool}, which is not installed"
            ));
        }
        return Ok((tool, recorder_args(tool).unwrap_or_default()));
    }
    RECORDERS
        .iter()
        .find(|t| available(t))
        .map(|t| (*t, recorder_args(t).unwrap_or_default()))
        .ok_or_else(|| {
            "No microphone recorder found. Install pipewire (pw-record), pulseaudio-utils (parec) or alsa-utils (arecord).".into()
        })
}

/// Little-endian bytes to samples. An odd trailing byte is returned for the
/// next read.
pub fn to_samples(bytes: &[u8]) -> (Vec<i16>, Option<u8>) {
    let samples = bytes
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect();
    let rest = (bytes.len() % 2 == 1).then(|| bytes[bytes.len() - 1]);
    (samples, rest)
}

pub struct Mic {
    child: Child,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Mic {
    /// Start recording. Chunks arrive on the returned receiver until `stop`.
    pub fn start() -> Result<(Mic, Receiver<Vec<i16>>), String> {
        let preferred = std::env::var("OPENDIVE_RECORDER").ok();
        let (tool, args) = pick_recorder(preferred.as_deref(), on_path)?;
        Self::start_program(OsStr::new(tool), tool, &args)
    }

    /// Record from `program`, a recorder named `tool` in messages.
    fn start_program(
        program: &OsStr,
        tool: &str,
        args: &[String],
    ) -> Result<(Mic, Receiver<Vec<i16>>), String> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("could not start {tool}: {e}"))?;
        let mut out = child.stdout.take().ok_or("no recorder output")?;
        let mut err = child.stderr.take();
        let (tx, rx) = channel();
        let (ready_tx, ready_rx) = channel::<bool>();
        let thread = std::thread::Builder::new()
            .name("mic".into())
            .spawn(move || {
                let mut buf = vec![0u8; CHUNK * 2 + 1];
                let mut carry: Option<u8> = None;
                let mut first = true;
                loop {
                    let start = usize::from(carry.is_some());
                    if let Some(b) = carry {
                        buf[0] = b;
                    }
                    let n = match out.read(&mut buf[start..CHUNK * 2 + start]) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    if first {
                        first = false;
                        let _ = ready_tx.send(true);
                    }
                    let (samples, rest) = to_samples(&buf[..start + n]);
                    carry = rest;
                    if !samples.is_empty() && tx.send(samples).is_err() {
                        break;
                    }
                }
                if first {
                    let _ = ready_tx.send(false);
                }
            })
            .map_err(|e| e.to_string())?;
        // Wait for the first audio, or for the recorder to give up.
        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(true) => {}
            Ok(false) => {
                let _ = child.wait();
                let mut msg = String::new();
                if let Some(e) = err.as_mut() {
                    let _ = e.read_to_string(&mut msg);
                }
                let msg = msg.lines().last().unwrap_or("").trim().to_string();
                return Err(if msg.is_empty() {
                    format!("{tool} recorded nothing (is a microphone connected?)")
                } else {
                    format!("{tool}: {msg}")
                });
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{tool} did not start recording"));
            }
        }
        // Keep stderr drained so a chatty recorder never blocks on it.
        if let Some(mut e) = err {
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut e, &mut std::io::sink());
            });
        }
        Ok((
            Mic {
                child,
                thread: Some(thread),
            },
            rx,
        ))
    }

    /// Stop recording. Everything recorded so far has been sent when this
    /// returns, so the last word of a push to talk is not cut off.
    pub fn stop(mut self) {
        self.finish();
    }

    fn finish(&mut self) {
        // SIGTERM lets the recorder flush what it holds; SIGKILL if it lingers.
        let pid = self.child.id().to_string();
        let asked = Command::new("kill")
            .args(["-TERM", &pid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        let deadline = Instant::now() + Duration::from_millis(500);
        while asked && Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Mic {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.finish();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_first_installed_recorder() {
        let (tool, args) = pick_recorder(None, |t| t == "parec" || t == "arecord").unwrap();
        assert_eq!(tool, "parec");
        assert!(args.contains(&"--rate=16000".to_string()));
        assert!(args.contains(&"--format=s16le".to_string()));
        assert!(args.contains(&"--channels=1".to_string()));
        let (tool, args) = pick_recorder(None, |t| t == "arecord").unwrap();
        assert_eq!(tool, "arecord");
        assert_eq!(
            args.join(" "),
            "-q -t raw -f S16_LE -r 16000 -c 1 --buffer-time=40000"
        );
        let (tool, args) = pick_recorder(None, |_| true).unwrap();
        assert_eq!(tool, "pw-record");
        assert_eq!(args.last().map(String::as_str), Some("-"));
        assert!(args.windows(2).any(|w| w == ["--format", "s16"]));
        assert!(args.windows(2).any(|w| w == ["--rate", "16000"]));
    }

    #[test]
    fn no_recorder_says_what_to_install() {
        let e = pick_recorder(None, |_| false).unwrap_err();
        assert!(e.contains("pipewire") && e.contains("pulseaudio-utils"));
        assert!(e.contains("alsa-utils"));
    }

    #[test]
    fn the_preferred_recorder_wins_when_installed() {
        assert_eq!(
            pick_recorder(Some("arecord"), |_| true).unwrap().0,
            "arecord"
        );
        assert!(pick_recorder(Some("arecord"), |t| t != "arecord").is_err());
        assert!(pick_recorder(Some("sox"), |_| true).is_err());
        // Blank means no preference.
        assert_eq!(pick_recorder(Some(" "), |_| true).unwrap().0, "pw-record");
    }

    #[test]
    fn bytes_become_samples_with_a_carry() {
        let (s, rest) = to_samples(&[0x01, 0x00, 0xff, 0xff, 0x34]);
        assert_eq!(s, vec![1, -1]);
        assert_eq!(rest, Some(0x34));
        let (s, rest) = to_samples(&[0x00, 0x80]);
        assert_eq!(s, vec![i16::MIN]);
        assert_eq!(rest, None);
    }

    /// Scripts run through `sh` rather than executed directly: exec of a file
    /// just written can fail with "text file busy" while other tests fork.
    fn sh(p: &std::path::Path) -> String {
        p.to_string_lossy().into_owned()
    }

    fn script(name: &str, body: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("opendive-mic-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        (dir, p)
    }

    #[test]
    fn records_from_a_stand_in_recorder_until_stopped() {
        // 0.1 s of samples worth 0x0101, then it waits like a live microphone.
        let (dir, p) = script(
            "rec-ok",
            "head -c 3200 /dev/zero | tr '\\000' '\\001'\nexec sleep 30",
        );
        let (mic, rx) = Mic::start_program(OsStr::new("sh"), "arecord", &[sh(&p)]).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let t0 = Instant::now();
        mic.stop();
        assert!(t0.elapsed() < Duration::from_secs(2), "stop is prompt");
        let samples: Vec<i16> = rx.try_iter().flatten().collect();
        assert_eq!(samples.len(), 1600);
        assert!(samples.iter().all(|&v| v == 0x0101));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_recorder_that_fails_reports_its_error() {
        let (dir, p) = script(
            "rec-bad",
            "echo 'audio open error: No such device' >&2\nexit 1",
        );
        let e = Mic::start_program(OsStr::new("sh"), "arecord", &[sh(&p)])
            .err()
            .unwrap();
        assert_eq!(e, "arecord: audio open error: No such device");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
