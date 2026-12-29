//! Game database: Discord detectable-applications cache, sync, and paging.
//!
//! Ports the Electron-era database logic from `electron/src/main.js`
//! (`syncGameList`, `loadDatabaseCache`, `ensureDatabaseCache`,
//! `pageDatabaseGames`) and additionally owns the shared Windows path/exe
//! validators used by `library.rs` and `launcher.rs`.
//!
//! Requirements 1.1–1.7 and 2.3–2.6.

use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use tauri::{AppHandle, Manager};

use crate::error::{AppError, Result};
use crate::search::{create_matcher, index_game_name, SearchName};

const DISCORD_DETECTABLE_URL: &str = "https://discord.com/api/applications/detectable";
const USER_AGENT: &str = "DiscordFakeGameLauncherUI/0.1.0";

static HASH_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)^(?:a_)?[a-f\d]{32}$").unwrap());
static ID_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\d{17,20}$").unwrap());

// ── Data model ─────────────────────────────────────────────────────────────

/// One Windows executable entry of a detectable application.
///
/// Serialised camelCase (`name`, `isLauncher`) so it can cross the Tauri
/// command boundary unchanged from the Electron-era frontend format.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppExecutable {
    /// Relative Windows path, e.g. `apex/r5apex.exe` or `game.exe`.
    pub name: String,
    pub is_launcher: bool,
}

/// One parsed entry of Discord's detectable-applications list.
#[derive(Debug, Clone)]
pub struct DetectableApp {
    pub id: String,
    pub name: String,
    pub executables: Vec<AppExecutable>,
    pub artwork_url: Option<String>,
    /// Pre-indexed search representation of `name` (see `search::index_game_name`).
    pub search_name: SearchName,
}

/// In-memory cache of the parsed `gamelist.json`, held as Tauri managed state
/// behind a `Mutex` so searches never re-read the file (Requirement 1.7).
#[derive(Debug, Default)]
pub struct DatabaseCache {
    pub loaded: bool,
    pub game_list_path: PathBuf,
    pub games: Vec<DetectableApp>,
}

/// Result of a database sync, returned to the frontend.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncResult {
    pub updated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// One page item as sent to the frontend (internal fields stripped).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseGame {
    pub id: String,
    pub name: String,
    pub executables: Vec<AppExecutable>,
}

/// One page of database search results. Requirements 2.3–2.6.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PageResult {
    pub items: Vec<DatabaseGame>,
    pub offset: usize,
    pub limit: usize,
    pub has_more: bool,
}

// ── Path helpers ───────────────────────────────────────────────────────────

fn app_data_dir(app_handle: &AppHandle) -> Result<PathBuf> {
    app_handle
        .path()
        .app_data_dir()
        .map_err(|e| AppError::App(format!("Could not resolve the app data directory: {e}")))
}

fn gamelist_path(app_handle: &AppHandle) -> Result<PathBuf> {
    Ok(app_data_dir(app_handle)?.join("gamelist.json"))
}

// ── Windows path validators (shared with library.rs / launcher.rs) ─────────

/// Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `CONIN$`,
/// `CONOUT$`, `COM1`–`COM9`/`¹`–`³`, `LPT1`–`LPT9`/`¹`–`³`).
///
/// Mirrors the JS regex
/// `/^(?:con|prn|aux|nul|conin\$|conout\$|(?:com|lpt)[1-9¹²³]) *(?:\.|$)/i`
/// from `electron/src/main.js`: the name matches when, lowercased, the part
/// before the first `.` (with trailing spaces trimmed) equals a reserved token.
fn is_reserved_device_name(lower: &str) -> bool {
    let head_end = lower.find('.').unwrap_or(lower.len());
    let token = lower[..head_end].trim_end_matches(' ');
    matches!(
        token,
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "conin$"
            | "conout$"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "com¹"
            | "com²"
            | "com³"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
            | "lpt¹"
            | "lpt²"
            | "lpt³"
    )
}

/// Validate a single Windows path component (file or folder name).
///
/// Port of `isWindowsPathComponent` in `electron/src/main.js`:
/// - non-empty and at most 255 characters,
/// - contains none of `< > : " / \ | ? *` or C0 control characters,
/// - does not end with a dot or a space,
/// - is not a reserved Windows device name.
pub fn is_windows_path_component(name: &str) -> bool {
    if name.is_empty() || name.chars().count() > 255 {
        return false;
    }
    if name
        .chars()
        .any(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            || ('\u{0}'..='\u{1f}').contains(&c))
    {
        return false;
    }
    let last = name.chars().last().unwrap();
    if last == '.' || last == ' ' {
        return false;
    }
    let lower = name.to_lowercase();
    !is_reserved_device_name(&lower)
}

/// Validate a relative Windows path: every `/`- or `\`-separated component
/// must be a valid Windows path component.
///
/// Port of `isWindowsRelativePath`. An empty string or a trailing/doubled
/// separator produces an empty component and is rejected.
pub fn is_windows_relative_path(value: &str) -> bool {
    value.split(['/', '\\']).all(is_windows_path_component)
}

/// Check that `value` names an `.exe` file: the final path segment must end
/// with `.exe` (case-insensitive) and contain at least one character before
/// the extension, mirroring the JS regex `/(?:^|[\\/])[^\\/]+\.exe$/i`.
pub fn is_exe_name(value: &str) -> bool {
    let last_segment = value.rsplit(['/', '\\']).next().unwrap_or("");
    let lower = last_segment.to_lowercase();
    lower.ends_with(".exe") && lower.chars().count() >= 5
}

/// Canonical comparison key for a saved executable path: backslashes
/// normalised to forward slashes, lowercased. Port of `executableKey`.
pub fn executable_key(value: &str) -> String {
    value.replace('\\', "/").to_lowercase()
}

/// Normalise `/` and `\` separators to the platform path separator so the
/// stored relative exe path can be joined onto a native `PathBuf`.
pub fn normalize_exe_rel_path(exe: &str) -> String {
    exe.chars()
        .map(|c| if c == '/' || c == '\\' { std::path::MAIN_SEPARATOR } else { c })
        .collect()
}

// ── Raw gamelist parsing ───────────────────────────────────────────────────

/// Raw shape of one entry in Discord's detectable-applications payload.
#[derive(Debug, Deserialize)]
struct RawDetectableApp {
    #[serde(default)]
    id: serde_json::Value,
    #[serde(default)]
    name: serde_json::Value,
    #[serde(default)]
    executables: Option<Vec<RawExecutable>>,
    #[serde(default)]
    icon_hash: Option<String>,
    #[serde(default)]
    cover_image_hash: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawExecutable {
    #[serde(default)]
    name: Option<serde_json::Value>,
    #[serde(default)]
    os: serde_json::Value,
    #[serde(default)]
    is_launcher: Option<bool>,
}

/// Port of `getWindowsExecutables`: collect unique, valid Windows executable
/// paths for one app, preferring non-launcher entries and sorting launchers
/// last. Insertion order is preserved for equal categories.
fn windows_executables(app: &RawDetectableApp) -> Vec<AppExecutable> {
    let mut options: Vec<AppExecutable> = Vec::new();
    let mut index_by_key: HashMap<String, usize> = HashMap::new();

    for exe in app.executables.as_deref().unwrap_or(&[]) {
        let is_launcher = exe.is_launcher.unwrap_or(false);
        let os = match &exe.os {
            serde_json::Value::String(os) => os.to_lowercase(),
            _ => continue,
        };
        if os != "win32" {
            continue;
        }
        let name = match &exe.name {
            Some(serde_json::Value::String(name)) => name.trim().to_string(),
            _ => continue,
        };
        if name.is_empty() || !is_exe_name(&name) || !is_windows_relative_path(&name) {
            continue;
        }
        let key = executable_key(&name);
        match index_by_key.get(&key) {
            // Keep the first occurrence, but upgrade a launcher entry to a
            // non-launcher one when a better candidate appears.
            Some(&i) => {
                if options[i].is_launcher && !is_launcher {
                    options[i] = AppExecutable {
                        name,
                        is_launcher: false,
                    };
                }
            }
            None => {
                index_by_key.insert(key, options.len());
                options.push(AppExecutable {
                    name,
                    is_launcher,
                });
            }
        }
    }

    options.sort_by_key(|exe| exe.is_launcher as u8);
    options
}

/// Port of `toDatabaseGames`: parse the raw Discord payload into the indexed
/// cache model, keeping only entries with a non-empty name (Requirement 1.6)
/// and sorting case-insensitively by name.
fn parse_detectable_apps(raw: &[serde_json::Value]) -> Vec<DetectableApp> {
    let mut games = Vec::new();
    for value in raw {
        let app: RawDetectableApp = match serde_json::from_value(value.clone()) {
            Ok(app) => app,
            Err(_) => continue,
        };
        let name = match &app.name {
            serde_json::Value::String(name) => name.clone(),
            _ => continue,
        };
        if name.is_empty() {
            continue;
        }
        let id = match &app.id {
            serde_json::Value::String(id) => id.clone(),
            serde_json::Value::Number(id) => id.to_string(),
            _ => String::new(),
        };

        let executables = windows_executables(&app);

        let artwork_url = [app.icon_hash.as_deref(), app.cover_image_hash.as_deref()]
            .into_iter()
            .flatten()
            .find(|hash| HASH_RE.is_match(hash))
            .filter(|_| ID_RE.is_match(&id))
            .map(|hash| {
                format!("https://cdn.discordapp.com/app-icons/{id}/{hash}.png?size=256")
            });

        games.push(DetectableApp {
            id,
            name: name.clone(),
            executables,
            artwork_url,
            search_name: index_game_name(&name),
        });
    }

    games.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    games
}

// ── Cache lifecycle ────────────────────────────────────────────────────────

/// Load `gamelist.json` from disk into the managed cache, replacing the
/// previous contents. Mirrors `loadDatabaseCache`: parse failures keep the
/// old cache intact.
fn load_cache_from_disk(cache: &mut DatabaseCache, game_list_path: PathBuf) {
    let raw = match fs::read_to_string(&game_list_path) {
        Ok(raw) => raw,
        Err(_) => return,
    };
    let parsed: Vec<serde_json::Value> = match serde_json::from_str(&raw) {
        Ok(parsed) => parsed,
        Err(_) => return,
    };
    cache.games = parse_detectable_apps(&parsed);
    cache.game_list_path = game_list_path;
    cache.loaded = true;
}

/// Populate the managed cache from `gamelist.json` if it is not already loaded
/// for the current path. Requirement 1.7.
pub fn ensure_cache(app_handle: &AppHandle, db_cache: &Mutex<DatabaseCache>) -> Result<()> {
    let path = gamelist_path(app_handle)?;
    let mut cache = lock_cache(db_cache)?;
    if cache.loaded && cache.game_list_path == path {
        return Ok(());
    }
    load_cache_from_disk(&mut cache, path);
    Ok(())
}

fn lock_cache(db_cache: &Mutex<DatabaseCache>) -> Result<std::sync::MutexGuard<'_, DatabaseCache>> {
    db_cache
        .lock()
        .map_err(|_| AppError::App("Database cache lock poisoned.".to_string()))
}

/// Fetch the detectable-applications list, write `gamelist.json` when the
/// content changed (backing up the previous file to `.bak` first), and reload
/// the cache. Requirements 1.1–1.5.
pub async fn sync_game_list(
    app_handle: &AppHandle,
    db_cache: &Mutex<DatabaseCache>,
) -> Result<SyncResult> {
    let data_dir = app_data_dir(app_handle)?;
    fs::create_dir_all(&data_dir)?;
    let game_list_path = data_dir.join("gamelist.json");

    let local_trimmed: Option<String> = fs::read_to_string(&game_list_path)
        .ok()
        .map(|raw| raw.trim().to_string());

    let fetched = fetch_detectable_list().await;
    match fetched {
        Ok(text) => {
            let remote_trimmed = text.trim().to_string();
            let unchanged = local_trimmed.as_deref() == Some(remote_trimmed.as_str());
            if !unchanged {
                if local_trimmed.is_some() {
                    // Best-effort backup before overwriting (Requirement 1.5).
                    let backup = game_list_path.with_extension("json.bak");
                    let _ = fs::copy(&game_list_path, &backup);
                }
                let mut out = remote_trimmed;
                out.push('\n');
                fs::write(&game_list_path, out)?;
            }
            let mut cache = lock_cache(db_cache)?;
            load_cache_from_disk(&mut cache, game_list_path);
            Ok(SyncResult {
                updated: !unchanged,
                warning: None,
            })
        }
        Err(error) => {
            // Requirement 1.2: fall back to the local cache with a warning.
            if local_trimmed.is_some() {
                let mut cache = lock_cache(db_cache)?;
                load_cache_from_disk(&mut cache, game_list_path);
                Ok(SyncResult {
                    updated: false,
                    warning: Some(format!("Using the cached game list: {error}")),
                })
            } else {
                // Requirement 1.3: no database available at all.
                Err(AppError::App(format!(
                    "The game database is unavailable: {error}"
                )))
            }
        }
    }
}

async fn fetch_detectable_list() -> std::result::Result<String, AppError> {
    let response = reqwest::Client::new()
        .get(DISCORD_DETECTABLE_URL)
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/json")
        .send()
        .await?;
    if !response.status().is_success() {
        return Err(AppError::Http(format!(
            "Discord API error: {} {}",
            response.status().as_u16(),
            response.status().canonical_reason().unwrap_or("Unknown")
        )));
    }
    Ok(response.text().await?)
}

// ── Paging ─────────────────────────────────────────────────────────────────

/// Return one page of database games matching `filter`. Requirements
/// 2.3–2.6: pages of at most 500 items (frontend requests 200), `has_more`
/// set when at least one further match exists beyond this page.
pub fn page_database_games(
    db_cache: &Mutex<DatabaseCache>,
    filter: &str,
    offset: usize,
    limit: usize,
) -> Result<PageResult> {
    let page_size = if limit == 0 { 200 } else { limit.clamp(1, 500) };
    let matcher = create_matcher(filter);
    let term = filter.trim().to_lowercase();

    let cache = lock_cache(db_cache)?;

    let mut items: Vec<DatabaseGame> = Vec::new();
    let mut match_index = 0usize;
    let mut has_more = false;

    for game in &cache.games {
        let name_match = matcher(&game.search_name);
        let exe_match = game
            .executables
            .iter()
            .any(|exe| exe.name.to_lowercase().contains(term.as_str()));
        if !name_match && !exe_match {
            continue;
        }

        if match_index >= offset && items.len() < page_size {
            items.push(DatabaseGame {
                id: game.id.clone(),
                name: game.name.clone(),
                executables: game.executables.clone(),
            });
        }
        match_index += 1;

        if items.len() >= page_size && match_index > offset + page_size {
            has_more = true;
            break;
        }
    }

    Ok(PageResult {
        items,
        offset,
        limit: page_size,
        has_more,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_app(id: usize, name: &str) -> DetectableApp {
        DetectableApp {
            id: id.to_string(),
            name: name.to_string(),
            executables: Vec::new(),
            artwork_url: None,
            search_name: index_game_name(name),
        }
    }

    /// Build a cache with `count` synthetic games named "Game 0", "Game 1", …
    /// in insertion order (the paging order for an empty filter).
    fn make_cache(count: usize) -> DatabaseCache {
        DatabaseCache {
            loaded: true,
            game_list_path: PathBuf::from("gamelist.json"),
            games: (0..count).map(|i| make_app(i, &format!("Game {i}"))).collect(),
        }
    }

    /// Build a cache with `halo_count` games whose names contain "Halo",
    /// followed by `other_count` games whose names do not, so a "halo"
    /// filter matches only the first `halo_count` entries in cache order.
    fn make_halo_cache(halo_count: usize, other_count: usize) -> DatabaseCache {
        let mut games = Vec::new();
        let mut id = 0usize;
        for _ in 0..halo_count {
            games.push(make_app(id, &format!("Halo {id}")));
            id += 1;
        }
        for _ in 0..other_count {
            games.push(make_app(id, &format!("Other {id}")));
            id += 1;
        }
        DatabaseCache {
            loaded: true,
            game_list_path: PathBuf::from("gamelist.json"),
            games,
        }
    }

    fn page(cache: &DatabaseCache, filter: &str, offset: usize, limit: usize) -> PageResult {
        let owned = DatabaseCache {
            loaded: cache.loaded,
            game_list_path: cache.game_list_path.clone(),
            games: cache.games.clone(),
        };
        page_database_games(&Mutex::new(owned), filter, offset, limit).unwrap()
    }

    // ── Property 5: pagination covers all results without duplicates ────────
    // Iterating pages with offset incremented by limit until has_more is false
    // yields exactly N unique items, in cache order, for any N and page size.
    //
    // **Validates: Requirements 2.3, 2.4**

    #[test]
    fn property5_pages_cover_all_items_without_duplicates() {
        for (total, limit) in [(25usize, 10usize), (1, 10), (40, 7), (30, 500), (12, 12)] {
            let cache = make_cache(total);
            let expected_names: Vec<&str> =
                cache.games.iter().map(|g| g.name.as_str()).collect();

            let mut collected: Vec<DatabaseGame> = Vec::new();
            let mut offset = 0usize;
            loop {
                let result = page(&cache, "", offset, limit);
                assert_eq!(result.offset, offset);
                assert!(result.items.len() <= limit, "page must not exceed the page size");
                collected.extend(result.items.iter().cloned());
                if !result.has_more {
                    break;
                }
                offset += limit;
            }

            assert_eq!(
                collected.len(),
                total,
                "paging a list of {total} items with limit {limit} must yield exactly {total} items"
            );

            let mut ids: Vec<&str> = collected.iter().map(|g| g.id.as_str()).collect();
            ids.sort();
            ids.dedup();
            assert_eq!(ids.len(), total, "paged items must not contain duplicate IDs");

            let collected_names: Vec<&str> = collected.iter().map(|g| g.name.as_str()).collect();
            assert_eq!(
                collected_names, expected_names,
                "unfiltered pages must preserve full cache order"
            );
        }
    }

    // ── has_more correctness ────────────────────────────────────────────────
    // **Validates: Requirements 2.4**

    #[test]
    fn has_more_true_when_matches_remain_past_the_page() {
        let cache = make_cache(10);
        let result = page(&cache, "", 0, 5);
        assert_eq!(result.items.len(), 5);
        assert!(result.has_more, "5 of 10 games remain past offset 0 limit 5");
    }

    #[test]
    fn has_more_false_on_last_partial_page() {
        let cache = make_cache(10);
        let result = page(&cache, "", 5, 5);
        assert_eq!(result.items.len(), 5);
        assert!(!result.has_more, "second page of 10 games must be the last");
    }

    #[test]
    fn has_more_false_when_page_covers_everything() {
        let cache = make_cache(10);
        let result = page(&cache, "", 0, 10);
        assert_eq!(result.items.len(), 10);
        assert!(!result.has_more);
    }

    #[test]
    fn has_more_false_for_single_game_large_limit() {
        let cache = make_cache(1);
        let result = page(&cache, "", 0, 200);
        assert_eq!(result.items.len(), 1);
        assert!(!result.has_more);
    }

    // ── Limit clamping ───────────────────────────────────────────────────────
    // limit 0 → default 200; limit above 500 → clamped to 500.
    // **Validates: Requirements 2.3, 2.5**

    #[test]
    fn limit_zero_uses_default_page_size_of_200() {
        let cache = make_cache(300);
        let result = page(&cache, "", 0, 0);
        assert_eq!(result.limit, 200, "limit 0 must behave as the default 200");
        assert_eq!(result.items.len(), 200);
        assert!(result.has_more);
        let next = page(&cache, "", 200, 0);
        assert_eq!(next.items.len(), 100);
        assert!(!next.has_more);
    }

    #[test]
    fn limit_above_500_is_clamped_to_500() {
        let cache = make_cache(600);
        let result = page(&cache, "", 0, 600);
        assert_eq!(result.limit, 500, "limit 600 must be clamped to 500");
        assert_eq!(result.items.len(), 500, "a page must contain at most 500 items");
        assert!(result.has_more, "100 games remain past the clamped page");
        assert_eq!(result.items[0].name, "Game 0");
        assert_eq!(result.items[499].name, "Game 499");
    }

    #[test]
    fn clamped_page_follow_up_returns_remaining_games() {
        let cache = make_cache(501);
        let first = page(&cache, "", 0, 999);
        assert_eq!(first.limit, 500);
        assert_eq!(first.items.len(), 500);
        let second = page(&cache, "", 500, 999);
        assert_eq!(second.items.len(), 1);
        assert_eq!(second.items[0].name, "Game 500");
        assert!(!second.has_more);
    }

    #[test]
    fn limit_exactly_500_is_not_clamped() {
        let cache = make_cache(600);
        let result = page(&cache, "", 0, 500);
        assert_eq!(result.limit, 500);
        assert_eq!(result.items.len(), 500);
    }

    // ── Filter + pagination ─────────────────────────────────────────────────
    // Pages contain only matching games, and paging a filtered result covers
    // every match exactly once.
    // **Validates: Requirements 2.3, 2.4**

    #[test]
    fn filter_pages_contain_only_matching_games_and_page_through_matches() {
        let cache = make_halo_cache(10, 10);

        let first = page(&cache, "halo", 0, 5);
        assert_eq!(first.items.len(), 5, "first filtered page must be full");
        assert!(
            first
                .items
                .iter()
                .all(|g| g.name.to_lowercase().contains("halo")),
            "filtered pages must contain only matching games"
        );
        assert!(first.has_more, "5 more Halo games remain");

        let second = page(&cache, "halo", 5, 5);
        assert_eq!(second.items.len(), 5);
        assert!(
            second
                .items
                .iter()
                .all(|g| g.name.to_lowercase().contains("halo")),
            "second filtered page must contain only matching games"
        );
        assert!(!second.has_more, "all Halo games have been paged through");

        let ids: Vec<&str> = first
            .items
            .iter()
            .chain(second.items.iter())
            .map(|g| g.id.as_str())
            .collect();
        let mut unique = ids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), 10, "filtered pages must cover all 10 matches exactly once");
    }

    #[test]
    fn filter_with_no_matches_returns_empty_page() {
        let cache = make_halo_cache(10, 10);
        let result = page(&cache, "zzz", 0, 5);
        assert!(result.items.is_empty());
        assert!(!result.has_more);
    }
}
