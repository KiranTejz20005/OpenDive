//! OpenDive: a voice and screen agent for Windows and Linux in one small Rust binary.
pub mod audio;
pub mod bench;
pub mod brain;
pub mod commands;
pub mod computer;
pub mod config;
pub mod decide;
pub mod elements;
pub mod http;
pub mod image;
pub mod instant;
pub mod keycheck;
pub mod keys;
pub mod live;
pub mod mcp;
pub mod prompt;
pub mod providers;
pub mod replay;
pub mod routines;
pub mod safety;
pub mod tasks;
pub mod theme;
#[cfg(windows)]
pub mod win;
#[cfg(target_os = "linux")]
pub mod linux;
