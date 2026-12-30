//! Database commands: game-list sync and paged database search.
//!
//! Requirements 1.1–1.5 (sync with `.bak` backup, cache fallback warning,
//! hard error when no database exists) and 2.1–2.6 (paged search over the
//! cached detectable-applications list).

use std::sync::Mutex;

use tauri::{AppHandle, State};

use crate::game_db::{DatabaseCache, PageResult, SyncResult};

/// Fetch Discord's detectable-applications list, persist it (backing up the
/// previous `gamelist.json`), and reload the managed cache.
///
/// **Validates: Requirements 1.1–1.5** via `game_db::sync_game_list`.
#[tauri::command]
pub async fn sync_game_list(
    app_handle: AppHandle,
    db_cache: State<'_, Mutex<DatabaseCache>>,
) -> Result<SyncResult, String> {
    crate::game_db::sync_game_list(&app_handle, &db_cache)
        .await
        .map_err(|e| e.to_string())
}

/// Return one page of database games matching the optional `filter`, starting
/// at `offset`, with at most `limit` items (0 → default 200, capped at 500).
///
/// **Validates: Requirements 1.7, 2.1–2.6** via `game_db::ensure_cache` (lazy
/// cache population on first search) and `game_db::page_database_games`.
#[tauri::command]
pub async fn get_database_games(
    app_handle: AppHandle,
    filter: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
    db_cache: State<'_, Mutex<DatabaseCache>>,
) -> Result<PageResult, String> {
    crate::game_db::ensure_cache(&app_handle, &db_cache).map_err(|e| e.to_string())?;
    crate::game_db::page_database_games(
        &db_cache,
        filter.as_deref().unwrap_or(""),
        offset.unwrap_or(0),
        limit.unwrap_or(200),
    )
    .map_err(|e| e.to_string())
}
