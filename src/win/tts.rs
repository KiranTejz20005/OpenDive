//! Spoken replies with the built-in Windows voice (SAPI). Offline: no text
//! leaves the computer. A new reply cuts off the one still speaking.

use std::sync::mpsc::{Sender, channel};

use windows::Win32::Media::Speech::{ISpVoice, SPF_ASYNC, SPF_PURGEBEFORESPEAK, SpVoice};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::core::PCWSTR;

use super::wide;

#[derive(Clone)]
pub struct Voice {
    tx: Sender<Option<String>>,
}

impl Voice {
    pub fn start() -> Self {
        let (tx, rx) = channel::<Option<String>>();
        std::thread::Builder::new()
            .name("voice".into())
            .spawn(move || unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let voice: Option<ISpVoice> = CoCreateInstance(&SpVoice, None, CLSCTX_ALL).ok();
                for text in rx {
                    let Some(v) = &voice else { continue };
                    let w = wide(text.as_deref().unwrap_or(""));
                    let _ = v.Speak(
                        PCWSTR(w.as_ptr()),
                        (SPF_ASYNC.0 | SPF_PURGEBEFORESPEAK.0) as u32,
                        None,
                    );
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
