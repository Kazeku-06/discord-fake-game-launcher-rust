//! Process launcher: running-process tracking, pending-launch deduplication,
//! and Rich Presence cancellation.
//!
//! Ports the Electron-era process management from `electron/src/main.js`
//! (`runningProcesses`, `pendingLaunches`, `startGameProcess`,
//! `stopGameProcess`) to Rust. This module currently provides the shared
//! state types and game-identity helpers; the spawn/stop functions
//! (`find_fake_window_binary`, `ensure_fake_exe`, `spawn_game`, `stop_game`)
//! are added by tasks 4.2–4.5.
//!
//! Requirements 4.3 (running process map), 4.8 (pending launch
//! deduplication), and 6.1 (RPC cancellation store).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tokio::process::Child;
use tokio::sync::Notify;

/// Canonical identity of a game: `"<appId>::<exe>"`, empty when both parts
/// are empty. Port of `makeGameKey` in `electron/src/launcher-state.js`;
/// delegated to `library::make_game_key` so the identity rule has a single
/// source of truth shared with library deduplication.
pub fn make_game_key(app_id: &str, exe: &str) -> String {
    crate::library::make_game_key(app_id, exe)
}

/// Running game processes keyed by gameKey. Held as Tauri managed state.
/// Requirement 4.3.
pub type RunningProcesses = Mutex<HashMap<String, Child>>;

/// In-flight launch deduplication: while a launch for a gameKey is under way,
/// the map holds a `Notify` that fires when the launch completes, so repeated
/// `launch_game` calls for the same game await the same outcome instead of
/// spawning twice. Requirement 4.8.
pub type PendingLaunches = Mutex<HashMap<String, Arc<Notify>>>;

/// Cancellation-token store for Rich Presence IPC tasks (new-mechanism games
/// with no executables). Keyed by gameKey; `stop_game` cancels the token so
/// the detached `publish_discord_activity` task shuts down. Requirement 6.1.
pub type RpcCancellations = Mutex<HashMap<String, tokio_util::sync::CancellationToken>>;

/// A game reference crossing the Tauri command boundary (launch/stop/open
/// folder). Same camelCase shape (`appId`, `name`, `exe`) the Electron
/// frontend already sends.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GameRef {
    #[serde(default)]
    pub app_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub exe: String,
}

impl GameRef {
    pub fn game_key(&self) -> String {
        make_game_key(&self.app_id, &self.exe)
    }
}

/// Result of a launch attempt, mirroring the Electron
/// `launcher/launchGame` payload (`exePath`, `gameKey`, `running`,
/// `alreadyRunning`, `error`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchResult {
    pub ok: bool,
    pub exe_path: String,
    pub game_key: String,
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub already_running: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Result of a stop request, mirroring the Electron `launcher/stopGame`
/// payload (`stopped`, `gameKey`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StopResult {
    pub ok: bool,
    pub stopped: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub game_key: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_key_formats_app_id_and_exe() {
        assert_eq!(make_game_key("123", "game.exe"), "123::game.exe");
        assert_eq!(make_game_key("", ""), "");
    }

    #[test]
    fn game_ref_derives_its_own_key() {
        let game = GameRef {
            app_id: "456".to_string(),
            name: "Some Game".to_string(),
            exe: "bin/game.exe".to_string(),
        };
        assert_eq!(game.game_key(), "456::bin/game.exe");
    }

    #[test]
    fn game_ref_serialises_camel_case_and_tolerates_defaults() {
        // **Validates: Requirements 4.2, 4.3**
        // The command boundary uses the Electron-era camelCase shape; missing
        // fields fall back to empty strings instead of failing deserialisation.
        let game: GameRef =
            serde_json::from_str(r#"{ "appId": "1", "name": "G" }"#).unwrap();
        assert_eq!(game.exe, "");
        assert_eq!(game.game_key(), "1::");

        let json = serde_json::to_string(&game).unwrap();
        assert!(json.contains("\"appId\""));
    }

    #[test]
    fn launch_and_stop_results_serialise_camel_case() {
        let launch = LaunchResult {
            ok: true,
            exe_path: "C:/games/1/g.exe".to_string(),
            game_key: "1::g.exe".to_string(),
            running: true,
            already_running: None,
            error: None,
        };
        let json = serde_json::to_string(&launch).unwrap();
        assert!(json.contains("\"exePath\""));
        assert!(json.contains("\"gameKey\""));
        assert!(!json.contains("\"alreadyRunning\""));
        assert!(!json.contains("\"error\""));

        let stop = StopResult {
            ok: true,
            stopped: false,
            game_key: Some("1::g.exe".to_string()),
        };
        let json = serde_json::to_string(&stop).unwrap();
        assert!(json.contains("\"gameKey\""));
    }
}
