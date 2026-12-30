//! Launcher commands: launch/stop a running game, report the running
//! gameKeys, and open a game's fake-executable folder in the system file
//! manager.
//!
//! Thin transport wrappers over `crate::launcher` (ports of the Electron
//! IPC handlers `launcher/launchGame`, `launcher/stopGame`,
//! `launcher/getRunningGames` and `launcher/openGameFolder`). `AppError` is
//! stringified at the command boundary; recoverable outcomes (unknown
//! gameKey, missing folder, invalid path) round-trip as successful
//! `{ ok, ... }` payloads exactly like their Electron counterparts so the
//! ported frontend can branch on them.
//!
//! Requirements 4.6 and 8.1–8.2. `launch_game` delegates wholly to
//! `launcher::spawn_game` (task 6.4's core, Requirements 4.1–4.8, 6.1,
//! 11.3–11.4), including its Windows-fake-exe / Rich-Presence dispatch; the
//! wrapper exists so `lib.rs`'s registration of the command resolves while
//! keeping all launch decision logic in one place.

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tauri::{AppHandle, Manager, State};

use crate::game_db::DatabaseCache;
use crate::launcher::{
    GameRef, LaunchResult, PendingLaunches, RunningProcesses, RpcCancellations, StopResult,
};

/// Result of an open-folder request, mirroring the Electron
/// `launcher/openGameFolder` payload (`{ ok, error }`). Requirements 8.1–8.2.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenFolderResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Folder that holds a game's fake executable:
/// `<userData>/games/<appId>/<dir-of-exe>`.
///
/// Validation mirrors `library::game_exe_destination` (Windows path
/// validators plus the `.exe` name check); the parent of the resulting exe
/// path is the folder to open. Returns `AppError::App("Invalid executable
/// path.")` for a malformed appId/exe pair, matching the library's message.
fn game_folder_path(app_data: &Path, game: &GameRef) -> crate::error::Result<PathBuf> {
    let dest_exe =
        crate::library::game_exe_destination(app_data, &game.app_id, &game.exe)?;
    dest_exe
        .parent()
        .map(|p| p.to_path_buf())
        .ok_or_else(|| {
            crate::error::AppError::App("Invalid game folder path.".to_string())
        })
}

/// Launch a game: dispatches to `launcher::spawn_game`, which routes
/// Windows exe-based games through the fake-process path and RPC-only games
/// (empty `executables`, Linux) through the Rich Presence branch, with
/// pending-launch deduplication and running-state reporting.
///
/// **Validates: Requirements 4.1–4.4, 4.7, 4.8, 6.1, 11.3–11.4** via
/// `launcher::spawn_game`.
#[tauri::command]
pub async fn launch_game(
    game: GameRef,
    app_handle: AppHandle,
    running: State<'_, RunningProcesses>,
    pending: State<'_, PendingLaunches>,
    db_cache: State<'_, Mutex<DatabaseCache>>,
    rpc_cancels: State<'_, RpcCancellations>,
) -> Result<LaunchResult, String> {
    crate::launcher::spawn_game(game, app_handle, running, pending, db_cache, rpc_cancels)
        .await
        .map_err(|e| e.to_string())
}

/// Stop one game (identified by its `game` payload) or every running game
/// (when `game` is absent/`null`). Kill-and-await semantics live in
/// `launcher::stop_game`.
///
/// **Validates: Requirement 4.6** via `launcher::stop_game` (kill plus
/// awaited exit, unknown gameKey as a `stopped: false` no-op, stop-all for
/// `None`), and Requirement 6.6 via its Rich Presence token cancellation.
#[tauri::command]
pub async fn stop_game(
    game: Option<GameRef>,
    running: State<'_, RunningProcesses>,
    rpc_cancels: State<'_, RpcCancellations>,
) -> Result<StopResult, String> {
    let game_key = game.as_ref().map(|g| g.game_key());
    crate::launcher::stop_game(game_key, &running, &rpc_cancels)
        .await
        .map_err(|e| e.to_string())
}

/// Report every gameKey currently running — fake processes and Rich
/// Presence sessions alike — so the sidebar running indicators stay in sync.
///
/// **Validates: Requirement 4.3** via `launcher::running_game_keys` (union
/// of the running-process map and the RPC cancellation map; core-level union
/// cases are covered by `src-tauri/src/launcher.rs` tests).
#[tauri::command]
pub async fn get_running_games(
    running: State<'_, RunningProcesses>,
    rpc_cancels: State<'_, RpcCancellations>,
) -> Result<Vec<String>, String> {
    Ok(crate::launcher::running_game_keys(&running, &rpc_cancels))
}

/// Open the folder containing a game's fake executable in the system file
/// manager.
///
/// Port of the Electron `launcher/openGameFolder` handler: the folder is
/// derived from the same validated destination path the launcher copies the
/// fake exe to, a missing folder is reported through the payload rather than
/// a rejected promise (`shell.openPath` behaviour), and the folder itself is
/// opened with the `opener` plugin.
///
/// **Validates: Requirements 8.1–8.2** (folder opened when present,
/// `error` surfaced when it is not).
#[tauri::command]
pub async fn open_game_folder(
    game: GameRef,
    app_handle: AppHandle,
) -> Result<OpenFolderResult, String> {
    let app_data = app_handle
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?;

    let folder = match game_folder_path(&app_data, &game) {
        Ok(folder) => folder,
        Err(_) => {
            // Same recoverable-outcome shape as the Electron handler's
            // catch branch: `{ ok: false, error }` rather than a throw.
            return Ok(OpenFolderResult {
                ok: false,
                error: Some("Invalid executable path.".to_string()),
            });
        }
    };

    if !folder.exists() {
        return Ok(OpenFolderResult {
            ok: false,
            error: Some("Game folder does not exist.".to_string()),
        });
    }

    tauri_plugin_opener::open_path(&folder, None::<&str>)
        .map_err(|e| e.to_string())?;

    Ok(OpenFolderResult {
        ok: true,
        error: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    fn game_ref(app_id: &str, exe: &str) -> GameRef {
        GameRef {
            app_id: app_id.to_string(),
            name: "Game".to_string(),
            exe: exe.to_string(),
        }
    }

    // ── get_running_games wiring ───────────────────────────────────────────
    // The union/dedup/sort behaviour itself is covered by the tests next to
    // `launcher::running_game_keys` in `src-tauri/src/launcher.rs` (incl.
    // real-child cases); here the command-module side checks the
    // RPC-token-only wiring a `RunningProcesses` map cannot express in a
    // unit test (a tokio `Child` is not constructible).

    #[test]
    fn running_keys_empty_when_no_process_or_rpc_session_exists() {
        // **Validates: Requirement 4.3**
        let running: RunningProcesses = Mutex::new(HashMap::new());
        let rpc: RpcCancellations = Mutex::new(HashMap::new());
        assert!(crate::launcher::running_game_keys(&running, &rpc).is_empty());
    }

    #[test]
    fn running_keys_report_rpc_only_games_as_running() {
        // **Validates: Requirements 4.3, 6.1**
        let running: RunningProcesses = Mutex::new(HashMap::new());
        let rpc: RpcCancellations = Mutex::new(HashMap::new());
        rpc.lock()
            .unwrap()
            .insert("2::b.exe".to_string(), tokio_util::sync::CancellationToken::new());
        let keys = crate::launcher::running_game_keys(&running, &rpc);
        assert_eq!(keys, vec!["2::b.exe".to_string()]);
    }

    // ── game_folder_path ──────────────────────────────────────────────────

    #[test]
    fn folder_is_parent_of_validated_exe_destination() {
        // **Validates: Requirement 8.1**
        let root = Path::new("/userData");
        let folder = game_folder_path(root, &game_ref("123", "apex/r5apex.exe")).unwrap();
        assert_eq!(folder, root.join("games").join("123").join("apex"));
        let folder = game_folder_path(root, &game_ref("123", "game.exe")).unwrap();
        assert_eq!(folder, root.join("games").join("123"));
    }

    #[test]
    fn folder_rejects_invalid_app_id_or_exe() {
        // **Validates: Requirements 3.7, 8.1**
        let root = Path::new("/userData");
        assert!(game_folder_path(root, &game_ref("12:3", "game.exe")).is_err());
        assert!(game_folder_path(root, &game_ref("123", "game.txt")).is_err());
        assert!(game_folder_path(root, &game_ref("", "game.exe")).is_err());
    }

    // ── payload shapes ────────────────────────────────────────────────────

    #[test]
    fn open_folder_result_serialises_electron_payload_shape() {
        // **Validates: Requirements 8.1, 8.2**
        let ok = serde_json::to_string(&OpenFolderResult {
            ok: true,
            error: None,
        })
        .unwrap();
        assert_eq!(ok, r#"{"ok":true}"#);

        let failed = serde_json::to_string(&OpenFolderResult {
            ok: false,
            error: Some("Game folder does not exist.".to_string()),
        })
        .unwrap();
        assert!(failed.contains(r#""ok":false"#));
        assert!(failed.contains(r#""error":"Game folder does not exist.""#));
    }

    #[test]
    fn stop_result_serialises_electron_payload_shape() {
        // **Validates: Requirement 4.6**
        let payload = StopResult {
            ok: true,
            stopped: true,
            game_key: Some("123::game.exe".to_string()),
        };
        let json = serde_json::to_string(&payload).unwrap();
        assert!(json.contains(r#""gameKey":"123::game.exe""#));
        let all = serde_json::to_string(&StopResult {
            ok: true,
            stopped: false,
            game_key: None,
        })
        .unwrap();
        assert!(!all.contains("gameKey"));
    }
}
