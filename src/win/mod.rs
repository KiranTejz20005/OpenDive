//! Windows platform layer. Everything here is plain Win32 through the
//! `windows` crate: no runtime, no web view, no framework.

pub mod app;
pub mod audio;
pub mod capture;
pub mod computer;
pub mod creds;
pub mod hook;
pub mod input;
pub mod paint;
pub mod settings;
pub mod shell;
pub mod tts;
pub mod ui;
pub mod uia;

/// A NUL-terminated UTF-16 string for Win32.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// UTF-16 buffer (up to the first NUL) -> String.
pub fn from_wide(w: &[u16]) -> String {
    let n = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..n])
}

/// Per-monitor DPI awareness: screenshots, the pointer and UI Automation all
/// work in physical pixels. Call once, first thing.
pub fn dpi_aware() {
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}
