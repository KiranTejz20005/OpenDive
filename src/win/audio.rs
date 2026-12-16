//! Microphone capture with waveIn: 16 kHz mono 16-bit, 20 ms buffers, sent
//! as PCM chunks on a channel until stopped. No audio is kept on disk.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use windows::Win32::Media::Audio::{
    CALLBACK_NULL, HWAVEIN, WAVE_FORMAT_PCM, WAVE_MAPPER, WAVEFORMATEX, WAVEHDR, WHDR_DONE,
    waveInAddBuffer, waveInClose, waveInOpen, waveInPrepareHeader, waveInReset, waveInStart,
    waveInUnprepareHeader,
};
use windows::core::PSTR;

use crate::audio::RATE;

const CHUNK: usize = 320; // samples: 20 ms
const BUFFERS: usize = 8;

pub struct Mic {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Mic {
    /// Start recording. Chunks arrive on the returned receiver until `stop`.
    pub fn start() -> Result<(Mic, Receiver<Vec<i16>>), String> {
        let (tx, rx) = channel();
        let (ready_tx, ready_rx) = channel::<Result<(), String>>();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::Builder::new()
            .name("mic".into())
            .spawn(move || unsafe {
                let fmt = WAVEFORMATEX {
                    wFormatTag: WAVE_FORMAT_PCM as u16,
                    nChannels: 1,
                    nSamplesPerSec: RATE,
                    nAvgBytesPerSec: RATE * 2,
                    nBlockAlign: 2,
                    wBitsPerSample: 16,
                    cbSize: 0,
                };
                let mut h = HWAVEIN::default();
                if waveInOpen(Some(&mut h), WAVE_MAPPER, &fmt, None, None, CALLBACK_NULL) != 0 {
                    let _ = ready_tx.send(Err(
                        "no microphone (check Windows privacy settings for microphone access)"
                            .into(),
                    ));
                    return;
                }
                let mut bufs: Vec<Vec<i16>> = (0..BUFFERS).map(|_| vec![0i16; CHUNK]).collect();
                let mut hdrs: Vec<WAVEHDR> = bufs
                    .iter_mut()
                    .map(|b| WAVEHDR {
                        lpData: PSTR(b.as_mut_ptr() as *mut u8),
                        dwBufferLength: (CHUNK * 2) as u32,
                        ..Default::default()
                    })
                    .collect();
                let size = size_of::<WAVEHDR>() as u32;
                for hd in hdrs.iter_mut() {
                    waveInPrepareHeader(h, hd, size);
                    waveInAddBuffer(h, hd, size);
                }
                waveInStart(h);
                let _ = ready_tx.send(Ok(()));
                let mut next = 0;
                while !flag.load(Ordering::SeqCst) {
                    let hd = &mut hdrs[next];
                    std::sync::atomic::compiler_fence(Ordering::SeqCst);
                    let flags = std::ptr::addr_of!(hd.dwFlags).read_unaligned();
                    if flags & WHDR_DONE != 0 {
                        let rec = std::ptr::addr_of!(hd.dwBytesRecorded).read_unaligned();
                        let n = (rec as usize / 2).min(CHUNK);
                        if tx.send(bufs[next][..n].to_vec()).is_err() {
                            break;
                        }
                        hd.dwFlags = flags & !WHDR_DONE;
                        hd.dwBytesRecorded = 0; // so the drain below can't send it twice
                        waveInAddBuffer(h, hd, size);
                        next = (next + 1) % BUFFERS;
                    } else {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                // Reset hands back every queued buffer, the half-filled one
                // too; send what they hold, in order, so the last word of a
                // push to talk is not cut off.
                waveInReset(h);
                for k in 0..BUFFERS {
                    let i = (next + k) % BUFFERS;
                    let hd = &hdrs[i];
                    std::sync::atomic::compiler_fence(Ordering::SeqCst);
                    let flags = std::ptr::addr_of!(hd.dwFlags).read_unaligned();
                    let rec = std::ptr::addr_of!(hd.dwBytesRecorded).read_unaligned();
                    let n = (rec as usize / 2).min(CHUNK);
                    if flags & WHDR_DONE != 0 && n > 0 && tx.send(bufs[i][..n].to_vec()).is_err() {
                        break;
                    }
                }
                for hd in hdrs.iter_mut() {
                    waveInUnprepareHeader(h, hd, size);
                }
                waveInClose(h);
                drop(bufs);
            })
            .map_err(|e| e.to_string())?;
        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok((
                Mic {
                    stop,
                    thread: Some(thread),
                },
                rx,
            )),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("the microphone did not start".into()),
        }
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Mic {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}
