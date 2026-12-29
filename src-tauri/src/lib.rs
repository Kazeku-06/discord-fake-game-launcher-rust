pub mod error;
pub mod game_db;
pub mod launcher;
pub mod library;
pub mod search;

use std::collections::HashMap;
use std::sync::Mutex;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // Managed state shared by database/library/launcher commands.
        .manage(Mutex::new(game_db::DatabaseCache::default()))
        // Launcher state: running processes, pending-launch deduplication,
        // and Rich Presence cancellation tokens (tasks 4.1–4.5, 5.4).
        .manage(launcher::RunningProcesses::new(HashMap::new()))
        .manage(launcher::PendingLaunches::new(HashMap::new()))
        .manage(launcher::RpcCancellations::new(HashMap::new()))
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
