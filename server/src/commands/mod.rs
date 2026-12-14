//! The command layer, ported from `minter-desktop/src-tauri/src/lib.rs`.
//!
//! Every function here was a `#[tauri::command]`. The bodies are unchanged
//! apart from three mechanical substitutions documented in PORTED_FROM.md;
//! the transport lives in [`crate::http`].

pub mod batch;
pub mod calendar;
pub mod flip;
pub mod funds;
pub mod market;
pub mod mint;
pub mod misc;
pub mod os_keys;
pub mod raw;
pub mod settings;
pub mod ui_state;
pub mod vault;
