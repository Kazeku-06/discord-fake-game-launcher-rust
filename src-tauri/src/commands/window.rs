//! Window commands: custom title-bar controls for the frameless main window.
//!
//! Requirement 10.1 — `decorations: false` removes the native title bar, so
//! the renderer's minimize/close buttons invoke these commands instead.

use tauri::{AppHandle, Manager};

/// Minimize the main window (custom title-bar minimize button).
///
/// **Validates: Requirements 10.1** via `WebviewWindow::minimize` on the
/// window labelled `"main"` (Tauri v2's default label; `tauri.conf.json`
/// declares no explicit `label`).
#[tauri::command]
pub fn window_minimize(app_handle: AppHandle) -> Result<(), String> {
    match app_handle.get_webview_window("main") {
        Some(window) => window.minimize().map_err(|e| e.to_string()),
        None => Err("Main window not found.".to_string()),
    }
}

/// Close the main window (custom title-bar close button).
///
/// **Validates: Requirements 10.1** via `WebviewWindow::close` on the
/// window labelled `"main"`.
#[tauri::command]
pub fn window_close(app_handle: AppHandle) -> Result<(), String> {
    match app_handle.get_webview_window("main") {
        Some(window) => window.close().map_err(|e| e.to_string()),
        None => Err("Main window not found.".to_string()),
    }
}
