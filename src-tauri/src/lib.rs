pub mod commands;
pub mod discord_rpc;
pub mod error;
pub mod game_db;
pub mod launcher;
pub mod library;
pub mod search;

use std::collections::HashMap;
use std::sync::Mutex;

/// Slot holding the update offered by the most recent startup check, for
/// task 7.3's `update_install` / `update_quit_and_install` commands (the
/// Rust counterpart of Electron main.js's `pendingUpdateInfo` variable).
///
/// The updater plugin never auto-downloads here — the check only stores the
/// offered [`tauri_plugin_updater::Update`] and notifies the frontend, so
/// "Remind later" needs no server-side state at all: the modal is simply
/// dismissed and the prompt reappears on the next packaged launch because
/// every startup re-runs the check (Requirement 9.6). A check that finds no
/// newer version clears the slot again (Electron's `update-not-available`
/// handler nulling `pendingUpdateInfo`).
pub struct PendingUpdate(pub Mutex<Option<tauri_plugin_updater::Update>>);

/// Payload of the `updater://available` event: the same camelCase shape the
/// Electron renderer consumed on `update/available`
/// (`{ version, releaseName, releaseDate, releaseNotes }`), so the ported
/// modal reads one wire format for both fields it displays (version) and
/// sanitises (release notes).
///
/// `body` is the updater plugin's release-notes text (Tauri's `latest.json`
/// has no separate release-name field, so `releaseName` stays empty like the
/// Electron fallbacks) and `date` is the release's RFC-3339 timestamp when
/// the endpoint supplied one.
#[cfg_attr(any(debug_assertions, test), allow(dead_code))]
fn update_available_payload(
    version: &str,
    body: Option<&str>,
    date: Option<String>,
) -> serde_json::Value {
    serde_json::json!({
        "version": version,
        "releaseName": "",
        "releaseDate": date.unwrap_or_default(),
        "releaseNotes": body.unwrap_or(""),
    })
}

/// Startup update check — port of Electron main.js `maybeCheckForUpdates`.
///
/// Runs only in packaged builds: the `#[cfg(not(debug_assertions))]` block
/// mirrors `if (!app.isPackaged) return`, so development builds skip the
/// check entirely (Requirement 9.1). On an offered update the handler stores
/// it in the [`PendingUpdate`] managed state (for task 7.3's install
/// commands) and emits `updater://available` with the version/date/notes
/// payload (Requirement 9.2); updater-construction and check failures emit
/// `updater://error` with `{ message }` exactly like the Electron `error`
/// handler and the `checkForUpdates` catch (Requirement 9.5). The check
/// never downloads or installs — auto-download is deferred to the user's
/// modal confirmation — and a "no newer version" result just clears the
/// pending slot.
#[cfg_attr(debug_assertions, allow(unused_variables))]
async fn check_for_updates(app: tauri::AppHandle) {
    #[cfg(not(debug_assertions))]
    {
        use tauri::Emitter;
        use tauri::Manager;
        use tauri_plugin_updater::UpdaterExt;

        let emit_error = |message: String| {
            // Best-effort notification: a failing emit must not panic the
            // startup task (Requirement 9.5 surface, Electron parity).
            let _ = app.emit("updater://error", serde_json::json!({ "message": message }));
        };

        let updater = match app.updater() {
            Ok(updater) => updater,
            Err(e) => {
                emit_error(e.to_string());
                return;
            }
        };

        let update = match updater.check().await {
            Ok(Some(update)) => update,
            Ok(None) => {
                // update-not-available: no newer release on the endpoint;
                // make sure no stale offering survives (Req 9.6 next start).
                if let Ok(mut slot) = app.state::<PendingUpdate>().lock() {
                    *slot = None;
                }
                return;
            }
            Err(e) => {
                emit_error(e.to_string());
                return;
            }
        };

        // Read the offered metadata out of the update before it is moved
        // into the managed state slot.
        let version = update.version.clone();
        let body = update.body.clone();
        let date = update.date.clone();

        let payload = update_available_payload(
            &version,
            body.as_deref(),
            date.map(|d| d.to_string()),
        );

        // Park the offered update for task 7.3's install commands before
        // notifying, so the frontend can never confirm an install that has
        // no stored update behind it.
        if let Ok(mut slot) = app.state::<PendingUpdate>().lock() {
            *slot = Some(update);
        }

        let _ = app.emit("updater://available", payload);
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // `open_game_folder` opens a game's folder in the system file
        // manager through this plugin (Requirement 8.1); its permissions
        // are declared in `capabilities/default.json`.
        .plugin(tauri_plugin_opener::init())
        // Update checks against GitHub releases in packaged builds
        // (Requirement 9.1, task 7.1). Its configuration lives in
        // `tauri.conf.json` under `plugins.updater`.
        .plugin(tauri_plugin_updater::Builder::new().build())
        // Managed state shared by database/library/launcher commands.
        .manage(Mutex::new(game_db::DatabaseCache::default()))
        // Launcher state: running processes, pending-launch deduplication,
        // and Rich Presence cancellation tokens (tasks 4.1–4.5, 5.4).
        .manage(launcher::RunningProcesses::new(HashMap::new()))
        .manage(launcher::PendingLaunches::new(HashMap::new()))
        .manage(launcher::RpcCancellations::new(HashMap::new()))
        // Update offered by the most recent startup check; consumed by
        // task 7.3's updater commands (Electron `pendingUpdateInfo` port).
        .manage(PendingUpdate(Mutex::new(None)))
        // Startup update check (Requirement 9.1): spawned off the setup
        // hook so window creation and command registration never wait on
        // the GitHub endpoint; outcomes reach the frontend as
        // `updater://available` / `updater://error` events.
        .setup(|app| {
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                check_for_updates(handle).await;
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::database::sync_game_list,
            commands::database::get_database_games,
            commands::library::get_my_games,
            commands::library::add_game,
            commands::library::toggle_favorite,
            commands::library::delete_game,
            commands::launcher::launch_game,
            commands::launcher::stop_game,
            commands::launcher::get_running_games,
            commands::launcher::open_game_folder,
            commands::shortcut::create_shortcut,
            commands::window::window_minimize,
            commands::window::window_close,
            // Updater commands (Requirements 9.3–9.6, task 7.3).
            commands::updater::update_install,
            commands::updater::update_remind_later,
            commands::updater::update_quit_and_install,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── update_available_payload ──────────────────────────────────────────
    // The event-body shape itself (no AppHandle/updater endpoint needed);
    // the packaged-build check path additionally sits behind
    // `#[cfg(not(debug_assertions))]`, so only these pure pieces are
    // unit-testable here, matching the design doc's stance that the
    // updater flow needs a packaged build.

    #[test]
    fn available_payload_serialises_electron_modal_shape() {
        // **Validates: Requirement 9.2**
        let payload = update_available_payload(
            "0.6.0",
            Some("Release notes body"),
            Some("2026-12-29T00:00:00Z".to_string()),
        );
        assert_eq!(payload["version"], "0.6.0");
        assert_eq!(payload["releaseName"], "");
        assert_eq!(payload["releaseDate"], "2026-12-29T00:00:00Z");
        assert_eq!(payload["releaseNotes"], "Release notes body");
    }

    #[test]
    fn available_payload_falls_back_to_empty_metadata_fields() {
        // **Validates: Requirements 9.2, 9.5**
        // Missing notes/date degrade to the Electron fallbacks (empty
        // strings) rather than nulls, so the ported modal's field access
        // never trips on absent values.
        let payload = update_available_payload("0.6.0", None, None);
        assert_eq!(payload["version"], "0.6.0");
        assert_eq!(payload["releaseName"], "");
        assert_eq!(payload["releaseDate"], "");
        assert_eq!(payload["releaseNotes"], "");
    }

    #[test]
    fn pending_update_slot_starts_empty_for_remind_later_semantics() {
        // **Validates: Requirement 9.6**
        // No persisted dismissal: the slot begins (and is reset to) empty,
        // so the next startup's check re-offers the update and the modal
        // reappears.
        let pending = PendingUpdate(Mutex::new(None));
        assert!(pending.0.lock().unwrap().is_none());
    }
}
