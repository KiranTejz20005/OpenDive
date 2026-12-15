//! Freefall for Windows: a voice and screen agent in one small Rust binary.
pub mod brain;
pub mod commands;
pub mod computer;
pub mod config;
pub mod decide;
pub mod elements;
pub mod http;
pub mod image;
pub mod instant;
pub mod keys;
pub mod prompt;
pub mod providers;
pub mod safety;
pub mod tasks;
pub mod audio;
pub mod live;
pub mod mcp;
pub mod bench;
pub mod replay;
#[cfg(windows)]
pub mod win;
