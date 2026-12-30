//! Library commands: read and mutate the user's saved games.
//!
//! Thin wrappers over `crate::library` (ports of the Electron IPC handlers
//! `launcher/getMyGames`, `launcher/addGame`, `launcher/toggleFavorite` and
//! `launcher/deleteGame`). The underlying `library` functions are synchronous
//! (std::fs plus std::sync::Mutex guards), so every call runs inside
//! `tokio::task::spawn_blocking` to keep the async command runtime free of
//! blocking file I/O. `AppError` is stringified for the command boundary.
//!
//! Requirements 3.1–3.9.

use std::sync::Mutex;

use tauri::{AppHandle, Manager, State};

use crate::game_db::DatabaseCache;
use crate::launcher::{RpcCancellations, RunningProcesses};
use crate::library::{AddGameArgs, AddGameResult, DeleteResult, MyGame};

/// Read the saved library from `myGames.json`; missing/unparsable files yield
/// an empty list and legacy privacy-sensitive fields are stripped.
///
/// **Validates: Requirements 3.1, 3.9** via `library::load_my_games`.
#[tauri::command]
pub async fn get_my_games(app_handle: AppHandle) -> Result<Vec<MyGame>, String> {
    let handle = app_handle.clone();
    tokio::task::spawn_blocking(move || crate::library::load_my_games(&handle))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

/// Add a game to the library (deduplicated on appId + executable) and return
/// the saved entry plus its future fake-executable path.
///
/// **Validates: Requirements 3.2, 3.4, 3.6, 3.7, 3.8** via
/// `library::add_game`.
#[tauri::command]
pub async fn add_game(
    app_handle: AppHandle,
    db_cache: State<'_, Mutex<DatabaseCache>>,
    id: String,
    exe: String,
    custom: bool,
) -> Result<AddGameResult, String> {
    // Accept the injected state for signature parity with the database
    // commands; inside the blocking task the cache is re-resolved from the
    // owned AppHandle, because `State<'_>` borrows the invocation and cannot
    // be moved into the spawned closure.
    let _ = &db_cache;
    let handle = app_handle.clone();
    let args = AddGameArgs { id, exe, custom };
    tokio::task::spawn_blocking(move || {
        let cache = handle.state::<Mutex<DatabaseCache>>();
        crate::library::add_game(&handle, &cache, args)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

/// Flip the favourite flag of one saved entry and persist the library.
///
/// **Validates: Requirement 3.3** via `library::toggle_favorite`.
#[tauri::command]
pub async fn toggle_favorite(
    app_handle: AppHandle,
    app_id: String,
    exe: String,
) -> Result<MyGame, String> {
    let handle = app_handle.clone();
    tokio::task::spawn_blocking(move || {
        crate::library::toggle_favorite(&handle, &app_id, &exe)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

/// Message surfaced when deleting a running game is refused. Matches the
/// Electron renderer's log line for the same condition.
const DELETE_RUNNING_ERROR: &str = "Stop the running game before deleting it.";

/// Remove one saved entry from the library, reporting how many entries went.
///
/// A game that currently counts as running (fake child or live Rich
/// Presence token) is refused with [`DELETE_RUNNING_ERROR`] before any file
/// is touched — the Electron app enforced this only in the renderer, so the
/// Requirement 3.6 guard now lives at the command boundary where nothing
/// can bypass it.
///
/// **Validates: Requirements 3.5, 3.6** via `library::delete_game` plus
/// `launcher::game_is_running`.
#[tauri::command]
pub async fn delete_game(
    app_handle: AppHandle,
    running: State<'_, RunningProcesses>,
    rpc_cancels: State<'_, RpcCancellations>,
    app_id: String,
    exe: String,
) -> Result<DeleteResult, String> {
    let game_key = crate::library::make_game_key(&app_id, &exe);
    if crate::launcher::game_is_running(&running, &rpc_cancels, &game_key) {
        return Err(DELETE_RUNNING_ERROR.to_string());
    }
    let handle = app_handle.clone();
    tokio::task::spawn_blocking(move || crate::library::delete_game(&handle, &app_id, &exe))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    // The wrapped `library` behaviours (dedup, favourite toggle, delete,
    // validation errors) are covered by the unit tests in
    // `src-tauri/src/library.rs`; these command fns are thin transport
    // wrappers (AppHandle-bound, exercised at runtime through the invoke
    // handler), so no separate unit tests live here.
    //
    // **Validates: Requirements 3.1–3.9** via `crate::library` tests.
    #[test]
    fn command_module_reexports_shape() {
        // Compile-time smoke check that the serialisable result types used by
        // the commands round-trip through serde as camelCase JSON.
        let game = MyGame {
            app_id: "1".into(),
            name: "Game".into(),
            exe: "game.exe".into(),
            is_favorite: true,
        };
        let json = serde_json::to_string(&game).unwrap();
        assert!(json.contains("\"appId\""));
        assert!(json.contains("\"isFavorite\""));

        let deleted = DeleteResult { ok: true, removed: 1 };
        let json = serde_json::to_string(&deleted).unwrap();
        assert!(json.contains("\"ok\""));
        assert!(json.contains("\"removed\""));
    }

    #[test]
    fn delete_guard_key_matches_saved_entry_identity_and_message_is_stable() {
        // **Validates: Requirements 3.5, 3.6**
        // The delete command derives the guard key exactly as entries are
        // addressed (appId + exe pair), and the refusal message matches the
        // Electron renderer's log line so the migrated frontend reads the
        // same text.
        let key = crate::library::make_game_key("42", "apex/r5apex.exe");
        assert_eq!(key, "42::apex/r5apex.exe");
        assert_eq!(
            DELETE_RUNNING_ERROR,
            "Stop the running game before deleting it."
        );
    }
}
