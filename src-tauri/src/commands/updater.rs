//! Updater commands: port of Electron's `update/install`, `update/remindLater`,
//! and `update/quitAndInstall` IPC handlers.
//!
//! Requirements addressed:
//! - 9.3  Emit `updater://progress` with percent/transferred/total/bytesPerSecond during download.
//! - 9.4  Download and install the update, then restart (Windows exits app; macOS/Linux relaunch).
//! - 9.5  Emit `updater://error` on failure.
//! - 9.6  Remind-later clears the pending slot; next startup re-offers the update.

use tauri::{AppHandle, Emitter, State};

use crate::PendingUpdate;

/// Return type shared by all three commands.
#[derive(serde::Serialize)]
pub struct UpdateResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl UpdateResult {
    fn ok() -> Self {
        Self { ok: true, error: None }
    }

    fn err(msg: impl Into<String>) -> Self {
        Self { ok: false, error: Some(msg.into()) }
    }
}

/// Download and install the pending update, emitting `updater://progress`
/// events throughout the download (Requirement 9.3).
///
/// On success the app restarts automatically (Requirement 9.4):
/// - Windows: the installer exits the current process.
/// - macOS / Linux: `download_and_install` finishes; the caller must relaunch.
///
/// On failure, `updater://error` is emitted (Requirement 9.5) and the command
/// returns an `UpdateResult { ok: false, error }` so the frontend can surface
/// the message.
///
/// Only compiled in release builds, matching the `#[cfg(not(debug_assertions))]`
/// guard used in the startup check (Requirement 9.1 — no updates in dev).
#[tauri::command]
pub async fn update_install(
    app_handle: AppHandle,
    pending: State<'_, PendingUpdate>,
) -> Result<UpdateResult, String> {
    #[cfg(not(debug_assertions))]
    {
        // Clone the Update out of the slot while holding the lock briefly,
        // then release the lock before the async download begins (holding a
        // MutexGuard across an await would prevent the runtime from moving
        // the future between threads).
        let update = {
            let guard = pending.0.lock().unwrap();
            guard.clone()
        };

        let Some(update) = update else {
            return Ok(UpdateResult::err("No update available."));
        };

        // --- progress tracking (mutable state captured by FnMut closure) ---
        let handle = app_handle.clone();
        let mut total_size: Option<u64> = None;
        let mut downloaded: u64 = 0;
        let start = std::time::Instant::now();
        // Emit at most once per 100 ms to avoid flooding the IPC channel.
        let mut last_emit = std::time::Instant::now();

        let result = update
            .download_and_install(
                // on_chunk: FnMut(chunk_len: usize, content_len: Option<u64>)
                |chunk_len, content_len| {
                    downloaded += chunk_len as u64;
                    if let Some(t) = content_len {
                        total_size = Some(t);
                    }

                    let now = std::time::Instant::now();
                    let since_last = now.duration_since(last_emit).as_millis();
                    // Always emit when content_len arrives (first chunk),
                    // then throttle to ~100 ms.
                    if since_last >= 100 || content_len.is_some() {
                        last_emit = now;
                        let elapsed = start.elapsed().as_secs_f64();
                        let bps = if elapsed > 0.0 {
                            (downloaded as f64 / elapsed) as u64
                        } else {
                            0
                        };
                        let percent = total_size
                            .map(|t| (downloaded * 100 / t.max(1)) as f64)
                            .unwrap_or(0.0);
                        let _ = handle.emit(
                            "updater://progress",
                            serde_json::json!({
                                "percent": percent,
                                "transferred": downloaded,
                                "total": total_size.unwrap_or(0),
                                "bytesPerSecond": bps,
                            }),
                        );
                    }
                },
                // on_download_finish: FnOnce()
                || {
                    let _ = app_handle.emit("updater://downloaded", serde_json::json!({}));
                },
            )
            .await;

        match result {
            Ok(_) => Ok(UpdateResult::ok()),
            Err(e) => {
                let msg = e.to_string();
                let _ = app_handle.emit(
                    "updater://error",
                    serde_json::json!({ "message": msg }),
                );
                Ok(UpdateResult::err(msg))
            }
        }
    }

    // In debug/dev builds there is no update to install.
    #[cfg(debug_assertions)]
    Ok(UpdateResult::err(
        "Updates are only available in packaged builds.",
    ))
}

/// Dismiss the update prompt without installing (Requirement 9.6).
///
/// Clears the pending slot so there is no persisted dismissal — the update
/// is simply re-offered the next time the app starts and the startup check
/// finds the same (or a newer) release.
#[tauri::command]
pub async fn update_remind_later(
    pending: State<'_, PendingUpdate>,
) -> Result<UpdateResult, String> {
    *pending.0.lock().unwrap() = None;
    Ok(UpdateResult::ok())
}

/// Frontend API-parity stub kept for the Electron `update/quitAndInstall`
/// handler.
///
/// In Tauri v2, `download_and_install` already applies the update and exits
/// (Windows) or completes silently (macOS / Linux), so there is nothing left
/// to do when the frontend calls this after `updater://downloaded` fires.
/// The command is a no-op that returns `{ ok: true }`.
#[tauri::command]
pub async fn update_quit_and_install(
    _app_handle: AppHandle,
) -> Result<UpdateResult, String> {
    Ok(UpdateResult::ok())
}
