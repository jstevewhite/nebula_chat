//! Tauri command surface, split by domain.
//!
//! Each submodule owns one area of the IPC API; `lib.rs` keeps only `AppState`,
//! embedder setup, and `run()`. Commands are `pub` so `generate_handler!` can
//! name them by path.

pub mod app;
pub mod chat;
pub mod conversations;
pub mod mcp_servers;
pub mod memory;
pub mod settings;
pub mod skills;
pub mod tasks;
pub mod tools;
pub mod transfer;
