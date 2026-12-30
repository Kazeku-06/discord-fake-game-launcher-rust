//! Tauri command layer: thin wrappers over the core modules
//! (`game_db`, `library`, `launcher`, `discord_rpc`) that expose IPC handlers
//! to the frontend and translate `AppError` into command failures.
//!
//! Requirements 1.1–1.7, 2.x, 3.x, 4.x, 6.x, 7.x, 10.1 are served through
//! the commands registered here.

pub mod database;
pub mod launcher;
pub mod library;
pub mod shortcut;
pub mod updater;
pub mod window;
