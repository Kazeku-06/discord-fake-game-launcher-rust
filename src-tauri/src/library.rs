//! Library management: the user's saved games in `myGames.json`.
//!
//! Ports the Electron IPC handlers `launcher/getMyGames`, `launcher/addGame`,
//! `launcher/toggleFavorite` and `launcher/deleteGame` from
//! `electron/src/main.js` to Rust. Requirements 3.1–3.9.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tauri::{AppHandle, Manager};

use crate::error::{AppError, Result};
use crate::game_db::{normalize_exe_rel_path, DatabaseCache};

// Re-exported so validator unit tests (task 2.7) and the command layer can
// reach them as `library::is_windows_path_component` etc.
pub use crate::game_db::{
    executable_key, is_exe_name, is_windows_path_component, is_windows_relative_path,
};

const LEGACY_FIELDS: [&str; 3] = ["icon", "thumbnail", "igdbId"];

/// One saved library entry, persisted to `myGames.json` as camelCase JSON
/// (`appId`, `name`, `exe`, `isFavorite`) — same shape as the Electron era so
/// existing user libraries carry over unchanged.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MyGame {
    #[serde(default)]
    pub app_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub exe: String,
    #[serde(default)]
    pub is_favorite: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddGameArgs {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub exe: String,
    #[serde(default)]
    pub custom: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddGameResult {
    pub game: MyGame,
    pub exe_path: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteResult {
    pub ok: bool,
    pub removed: u32,
}

/// Resolve the app's userData directory (`app_data_dir`).
fn app_data_dir(app_handle: &AppHandle) -> Result<PathBuf> {
    app_handle
        .path()
        .app_data_dir()
        .map_err(|e| AppError::App(format!("Could not resolve the app data directory: {e}")))
}

/// Path of the persisted library file: `<userData>/myGames.json`.
pub fn my_games_path(app_handle: &AppHandle) -> Result<PathBuf> {
    Ok(app_data_dir(app_handle)?.join("myGames.json"))
}

/// Build the destination path of a game's fake executable:
/// `<userData>/games/<appId>/<exe>`.
///
/// Mirrors `getGameExecutablePath` in `electron/src/main.js`: both the appId
/// folder and the stored relative exe path must pass the Windows path
/// validators, otherwise `Invalid executable path.` is returned.
pub fn game_exe_destination(app_data: &Path, app_id: &str, exe: &str) -> Result<PathBuf> {
    if !is_windows_path_component(app_id)
        || !is_windows_relative_path(exe)
        || !is_exe_name(exe)
    {
        return Err(AppError::App("Invalid executable path.".to_string()));
    }
    let rel = normalize_exe_rel_path(exe);
    Ok(app_data.join("games").join(app_id).join(rel))
}

/// Remove legacy privacy-sensitive fields (`icon`, `thumbnail`, `igdbId`) from
/// one raw JSON entry. Returns the (possibly modified) value and whether
/// anything was stripped. Requirement 3.9.
fn strip_legacy_fields(mut value: serde_json::Value) -> (serde_json::Value, bool) {
    let mut changed = false;
    if let Some(obj) = value.as_object_mut() {
        for field in LEGACY_FIELDS {
            if obj.remove(field).is_some() {
                changed = true;
            }
        }
    }
    (value, changed)
}

/// Read `myGames.json`, silently returning an empty library when the file is
/// missing or unparsable. Legacy fields are stripped and, when present, the
/// cleaned list is written back. Requirements 3.1, 3.9.
pub fn load_my_games(app_handle: &AppHandle) -> Result<Vec<MyGame>> {
    let path = my_games_path(app_handle)?;

    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        // Missing or unreadable file → empty library, never a hard error.
        Err(_) => return Ok(Vec::new()),
    };

    let values: Vec<serde_json::Value> = match serde_json::from_str(&raw) {
        Ok(values) => values,
        // Unparsable file → empty library (same as Electron's readJsonIfExists).
        Err(_) => return Ok(Vec::new()),
    };

    let mut changed = false;
    let mut games = Vec::with_capacity(values.len());
    for value in values {
        let (value, stripped) = strip_legacy_fields(value);
        changed = changed || stripped;
        // Entries with unexpected shapes are skipped rather than failing the
        // whole library load.
        if let Ok(game) = serde_json::from_value::<MyGame>(value) {
            games.push(game);
        }
    }

    if changed {
        // Best-effort rewrite: a failure to persist the cleanup must not
        // prevent the library from loading.
        let _ = write_games_file(&path, &games);
    }

    Ok(games)
}

/// Persist the library as pretty JSON followed by a newline.
pub fn save_my_games(app_handle: &AppHandle, games: &[MyGame]) -> Result<()> {
    write_games_file(&my_games_path(app_handle)?, games)
}

fn write_games_file(path: &Path, games: &[MyGame]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut json = serde_json::to_string_pretty(games)?;
    json.push('\n');
    fs::write(path, json)?;
    Ok(())
}

/// Canonical identity of a saved entry: `"<appId>::<exe>"`, empty when both
/// parts are empty. Port of `makeGameKey` in `electron/src/launcher-state.js`.
pub fn make_game_key(app_id: &str, exe: &str) -> String {
    if app_id.is_empty() && exe.is_empty() {
        String::new()
    } else {
        format!("{app_id}::{exe}")
    }
}

/// Exact (appId, exe) equality — used by toggle/delete, which address an
/// entry exactly as it was saved.
pub(crate) fn matches_exact(game: &MyGame, app_id: &str, exe: &str) -> bool {
    game.app_id == app_id && game.exe == exe
}

/// Keyed (appId, exe) equality — used by add_game deduplication, which treats
/// `a\B.exe`, `a/b.exe` and `A/B.EXE` as the same executable.
pub(crate) fn matches_keyed(game: &MyGame, app_id: &str, exe: &str) -> bool {
    game.app_id == app_id && executable_key(&game.exe) == executable_key(exe)
}

/// Add a game to the library (or return the existing entry when the same
/// appId + executable is already saved). Requirements 3.1, 3.2, 3.7, 3.8.
pub fn add_game(
    app_handle: &AppHandle,
    db_cache: &Mutex<DatabaseCache>,
    args: AddGameArgs,
) -> Result<AddGameResult> {
    let app_data = app_data_dir(app_handle)?;
    fs::create_dir_all(&app_data)?;

    // Catalog lookup first: the app must still exist in the database cache.
    let (catalog_name, catalog_exes) = {
        let cache = db_cache
            .lock()
            .map_err(|_| AppError::App("Database cache lock poisoned.".to_string()))?;
        let catalog_game = cache
            .games
            .iter()
            .find(|game| game.id == args.id)
            .ok_or_else(|| {
                AppError::App(
                    "This app is no longer in the database. Please reopen the Database."
                        .to_string(),
                )
            })?;
        (
            catalog_game.name.clone(),
            catalog_game
                .executables
                .iter()
                .map(|exe| exe.name.clone())
                .collect::<Vec<String>>(),
        )
    };

    let input = args.exe.trim().to_string();
    let exe = if args.custom {
        if input.is_empty() {
            return Err(AppError::App(
                "Enter a Windows executable filename, such as game.exe.".to_string(),
            ));
        }
        let candidate = if input.to_lowercase().ends_with(".exe") {
            input.clone()
        } else {
            format!("{input}.exe")
        };
        // Custom names must be a bare .exe filename: no folders, no invalid
        // characters, no reserved device names, no trailing dot/space.
        if !is_windows_path_component(&input)
            || !is_exe_name(&candidate)
            || !is_windows_path_component(&candidate)
        {
            return Err(AppError::App(
                "Enter a valid Windows .exe filename without folders.".to_string(),
            ));
        }
        candidate
    } else {
        catalog_exes
            .iter()
            .find(|name| *name == input)
            .cloned()
            .ok_or_else(|| {
                AppError::App(
                    "Choose a listed executable or enter a custom filename.".to_string(),
                )
            })?
    };

    let exe_path =
        game_exe_destination(&app_data, &args.id, &exe)?.to_string_lossy().into_owned();

    let mut games = load_my_games(app_handle)?;
    if let Some(existing) = games
        .iter()
        .find(|game| matches_keyed(game, &args.id, &exe))
        .cloned()
    {
        // Requirement 3.2: never duplicate an existing (appId, exe) entry.
        return Ok(AddGameResult {
            game: existing,
            exe_path,
        });
    }

    let entry = MyGame {
        app_id: args.id,
        name: catalog_name,
        exe,
        is_favorite: false,
    };
    games.push(entry.clone());
    save_my_games(app_handle, &games)?;

    Ok(AddGameResult { game: entry, exe_path })
}

/// Flip the favourite flag of one saved entry and persist it.
/// Requirement 3.3.
pub fn toggle_favorite(app_handle: &AppHandle, app_id: &str, exe: &str) -> Result<MyGame> {
    let mut games = load_my_games(app_handle)?;
    let game = games
        .iter_mut()
        .find(|game| matches_exact(game, app_id, exe))
        .ok_or_else(|| AppError::App("Game not found in library.".to_string()))?;
    game.is_favorite = !game.is_favorite;
    let updated = game.clone();
    save_my_games(app_handle, &games)?;
    Ok(updated)
}

/// Remove one saved entry from the library. Requirement 3.5.
pub fn delete_game(app_handle: &AppHandle, app_id: &str, exe: &str) -> Result<DeleteResult> {
    let games = load_my_games(app_handle)?;
    let before = games.len();
    let filtered: Vec<MyGame> = games
        .into_iter()
        .filter(|game| !matches_exact(game, app_id, exe))
        .collect();
    let removed = (before - filtered.len()) as u32;
    if removed > 0 {
        save_my_games(app_handle, &filtered)?;
    }
    Ok(DeleteResult {
        ok: true,
        removed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn game(app_id: &str, exe: &str) -> MyGame {
        MyGame {
            app_id: app_id.to_string(),
            name: format!("Game {app_id}"),
            exe: exe.to_string(),
            is_favorite: false,
        }
    }

    // ── make_game_key ─────────────────────────────────────────────────────

    #[test]
    fn game_key_formats_app_id_and_exe() {
        assert_eq!(make_game_key("123", "game.exe"), "123::game.exe");
    }

    #[test]
    fn game_key_empty_when_both_parts_empty() {
        assert_eq!(make_game_key("", ""), "");
    }

    #[test]
    fn distinct_pairs_produce_distinct_keys() {
        // **Validates: Requirements 3.1, 3.2**
        let keys = [
            make_game_key("1", "a.exe"),
            make_game_key("1", "b.exe"),
            make_game_key("2", "a.exe"),
        ];
        assert_ne!(keys[0], keys[1]);
        assert_ne!(keys[0], keys[2]);
        assert_ne!(keys[1], keys[2]);
    }

    #[test]
    fn game_keys_differ_on_app_id_or_exe_change() {
        // **Validates: Requirements 3.1, 3.2**
        // Property 4: distinct (appId, exe) pairs produce distinct keys.
        let base = make_game_key("123", "game.exe");
        assert_ne!(base, make_game_key("456", "game.exe"));
        assert_ne!(base, make_game_key("123", "other.exe"));
        // Identity: the same pair always maps to the same key.
        assert_eq!(base, make_game_key("123", "game.exe"));
    }

    // ── entry matching ────────────────────────────────────────────────────

    #[test]
    fn keyed_match_is_separator_and_case_insensitive() {
        // **Validates: Requirement 3.2**
        let saved = game("1", "apex\\R5apex.exe");
        assert!(matches_keyed(&saved, "1", "apex/r5apex.EXE"));
        assert!(!matches_keyed(&saved, "1", "other.exe"));
        assert!(!matches_keyed(&saved, "2", "apex\\R5apex.exe"));
    }

    #[test]
    fn exact_match_requires_identical_exe_string() {
        let saved = game("1", "Game.exe");
        assert!(matches_exact(&saved, "1", "Game.exe"));
        assert!(!matches_exact(&saved, "1", "game.exe"));
    }

    // ── legacy field stripping ────────────────────────────────────────────

    #[test]
    fn legacy_fields_are_stripped_and_flagged() {
        // **Validates: Requirement 3.9**
        let raw: serde_json::Value = serde_json::json!({
            "appId": "1",
            "name": "Game",
            "exe": "game.exe",
            "isFavorite": true,
            "icon": "icon-hash",
            "thumbnail": "thumb-hash",
            "igdbId": 42
        });
        let (cleaned, changed) = strip_legacy_fields(raw);
        assert!(changed);
        let cleaned = cleaned.as_object().unwrap();
        assert!(!cleaned.contains_key("icon"));
        assert!(!cleaned.contains_key("thumbnail"));
        assert!(!cleaned.contains_key("igdbId"));
        assert_eq!(cleaned["appId"], "1");
        assert_eq!(cleaned["isFavorite"], true);

        let parsed: MyGame = serde_json::from_value(serde_json::to_value(cleaned).unwrap())
            .unwrap();
        assert_eq!(parsed.app_id, "1");
        assert!(parsed.is_favorite);
    }

    #[test]
    fn clean_entries_are_left_unchanged() {
        let raw: serde_json::Value =
            serde_json::json!({ "appId": "1", "name": "G", "exe": "g.exe" });
        let (_, changed) = strip_legacy_fields(raw);
        assert!(!changed);
    }

    #[test]
    fn my_game_serialises_camel_case() {
        let json = serde_json::to_string(&game("1", "a.exe")).unwrap();
        assert!(json.contains("\"appId\""));
        assert!(json.contains("\"isFavorite\""));
    }

    // ── validators (task 2.7) ─────────────────────────────────────────────

    #[test]
    fn path_component_rejects_every_separator_character() {
        // **Validates: Requirements 3.7, 3.8**
        // Property 3: a single component may never contain a path separator
        // (`\`, `/`) or any character Windows forbids in a name
        // (`: < > " | ? *`).
        let rejected = [
            "game\\subfolder",
            "game/subfolder",
            "game:data",
            "game<name",
            "game>name",
            "game\"quoted\"",
            "game|pipe",
            "game?wild",
            "game*star",
        ];
        for bad in rejected {
            assert!(
                !is_windows_path_component(bad),
                "component validator must reject {bad:?}"
            );
        }
    }

    #[test]
    fn relative_path_rejects_forbidden_characters_and_empty_segments() {
        // **Validates: Requirements 3.7, 3.8**
        // Property 3, relative-path form: characters that are invalid in any
        // component (`: < > " | ? *`) invalidate the whole path, and a
        // trailing/doubled separator yields an empty component, which is
        // rejected.
        let rejected = [
            "game:data",
            "game<name",
            "game>name",
            "game\"quoted\"",
            "game|pipe",
            "game?wild",
            "game*star",
            "game/",
            "game//game.exe",
        ];
        for bad in rejected {
            assert!(
                !is_windows_relative_path(bad),
                "relative-path validator must reject {bad:?}"
            );
        }
    }

    #[test]
    fn valid_components_and_relative_paths_are_accepted() {
        // **Validates: Requirements 3.7, 3.8**
        assert!(is_windows_path_component("game.exe"));
        // `/` and `\` are legal separators in a relative path even though a
        // single component may not contain them.
        assert!(is_windows_relative_path("subfolder/game.exe"));
        assert!(is_windows_relative_path("apex\\r5apex.exe"));
        assert!(is_windows_relative_path("game.exe"));
        assert!(is_windows_path_component("Game.exe"));
    }

    #[test]
    fn reserved_windows_device_names_are_rejected() {
        // **Validates: Requirements 3.7, 3.8**
        let rejected = [
            "CON", "PRN", "AUX", "NUL", "COM1", "LPT1", "con.exe", "lpt1.exe",
        ];
        for bad in rejected {
            assert!(
                !is_windows_path_component(bad),
                "reserved device name must be rejected: {bad:?}"
            );
        }
    }

    #[test]
    fn trailing_dot_or_space_is_rejected() {
        // **Validates: Requirements 3.7, 3.8**
        assert!(!is_windows_path_component("game."));
        assert!(!is_windows_path_component("game "));
        assert!(!is_windows_path_component("game.exe."));
    }

    #[test]
    fn empty_and_overlong_components_are_rejected() {
        // **Validates: Requirements 3.7, 3.8**
        assert!(!is_windows_path_component(""));
        assert!(!is_windows_path_component(&"a".repeat(256)));
        // Boundary: exactly 255 characters is still a valid component.
        assert!(is_windows_path_component(&"a".repeat(255)));
    }

    #[test]
    fn exe_destination_rejects_invalid_paths() {
        // **Validates: Requirements 3.7, 3.8**
        let root = Path::new("/userData");
        assert!(game_exe_destination(root, "123", "bin/game.exe").is_ok());
        assert!(game_exe_destination(root, "12:3", "game.exe").is_err());
        assert!(game_exe_destination(root, "123", "game.txt").is_err());
        assert!(game_exe_destination(root, "", "game.exe").is_err());
    }
}
