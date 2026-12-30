//! Process launcher: running-process tracking, pending-launch deduplication,
//! and Rich Presence cancellation.
//!
//! Ports the Electron-era process management from `electron/src/main.js`
//! (`runningProcesses`, `pendingLaunches`, `startGameProcess`,
//! `stopGameProcess`) to Rust. This module currently provides the shared
//! state types, game-identity helpers, sidecar-binary resolution
//! (`find_fake_window_binary`), per-game fake-exe materialisation
//! (`ensure_fake_exe`), the spawn path (`spawn_game`), the exit watcher
//! that cleans up after a fake process dies, process teardown
//! (`stop_game`), and the Rich Presence launch branch
//! (`spawn_rpc_activity`) for catalog games without executables.
//!
//! Requirements 4.1 (fake exe copied into `userData/games`), 4.2 (display
//! name argument), 4.3 (running process map), 4.4 (exit cleanup event),
//! 4.6 (kill + await exit), 4.7/4.8 (pending launch deduplication), 6.1
//! (Rich Presence launch branch, presence event, and its cancellation
//! store), 6.6 (Rich Presence abort on stop), and 11.3/11.4 (Linux never
//! copies or spawns a fake exe).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tauri::{AppHandle, Emitter, Manager};

use crate::discord_rpc::{publish_discord_activity, ActivityArgs};
use crate::error::{AppError, Result};
use crate::game_db::DatabaseCache;

use serde::{Deserialize, Serialize};
use tokio::process::Child;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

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
/// the detached `publish_discord_activity` task shuts down. Requirements 6.1
/// and 6.6.
pub type RpcCancellations = Mutex<HashMap<String, CancellationToken>>;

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

// ---------------------------------------------------------------------------
// Running-state queries (Requirements 4.3, 6.1, 10.8; guard for 3.6)
// ---------------------------------------------------------------------------

/// Whether a gameKey currently counts as running: a registered fake child
/// or a live Rich Presence cancellation token. Shared by the
/// `get_running_games` command, the launch already-running short-circuit's
/// semantics, and the delete guard in `commands/library.rs` (Requirement
/// 3.6: a running entry must not be deletable). The empty gameKey is never
/// running.
pub fn game_is_running(
    running: &RunningProcesses,
    rpc_cancels: &RpcCancellations,
    game_key: &str,
) -> bool {
    !game_key.is_empty()
        && (running.lock().unwrap().contains_key(game_key)
            || rpc_cancels.lock().unwrap().contains_key(game_key))
}

/// Every gameKey currently running: fake-process registrations plus Rich
/// Presence tokens, deduplicated and sorted so command payloads are stable
/// across invocations. Used by the `get_running_games` command.
pub fn running_game_keys(
    running: &RunningProcesses,
    rpc_cancels: &RpcCancellations,
) -> Vec<String> {
    let mut keys: Vec<String> = running.lock().unwrap().keys().cloned().collect();
    for key in rpc_cancels.lock().unwrap().keys() {
        if !keys.contains(key) {
            keys.push(key.clone());
        }
    }
    keys.sort();
    keys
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

// ---------------------------------------------------------------------------
// Process teardown (Requirement 4.6)
// ---------------------------------------------------------------------------

/// Stop one game (by gameKey) or every running game (when `game_key` is
/// `None`). Port of the Electron `launcher/stopGame` handler: an unknown
/// gameKey is a successful no-op reporting `stopped: false`, a present key
/// kills its child and awaits the exit before confirming, and `None`
/// applies that same treatment to every tracked process. A gameKey with no
/// child but a live Rich Presence token counts as running and is stopped by
/// cancelling that token (Requirement 6.6).
pub async fn stop_game(
    game_key: Option<String>,
    running: &RunningProcesses,
    rpc_cancels: &RpcCancellations,
) -> Result<StopResult> {
    match game_key {
        None => {
            // Stop all: snapshot the union of process keys and Rich Presence
            // keys, then release the locks before any await point (the
            // waiter task and per-game stop calls take the same mutexes).
            let mut keys: Vec<String> = running.lock().unwrap().keys().cloned().collect();
            for key in rpc_cancels.lock().unwrap().keys() {
                if !keys.contains(key) {
                    keys.push(key.clone());
                }
            }
            for key in &keys {
                stop_one(key, running, rpc_cancels).await?;
            }
            Ok(StopResult {
                ok: true,
                stopped: !keys.is_empty(),
                game_key: None,
            })
        }
        Some(key) => {
            let was_running = running.lock().unwrap().contains_key(&key)
                || rpc_cancels.lock().unwrap().contains_key(&key);
            if !was_running {
                return Ok(StopResult {
                    ok: true,
                    stopped: false,
                    game_key: Some(key),
                });
            }
            stop_one(&key, running, rpc_cancels).await?;
            Ok(StopResult {
                ok: true,
                stopped: true,
                game_key: Some(key),
            })
        }
    }
}

/// Kill and reap the child tracked under `key`, then abort any Rich Presence
/// task registered for the same gameKey (Requirement 6.6).
///
/// Port of `stopGameProcess` in `electron/src/main.js`:
/// - the child is taken out of the running map first, so the background
///   exit-waiter task registered by `spawn_game` cannot race the removal
///   (its remove-if-same-child guard mirrors the JS
///   `runningProcesses.get(gameKey) !== proc` check);
/// - `kill()` signals the process and `wait()` blocks until it has really
///   exited — the Rust counterpart of the JS `kill()` followed by
///   `await once(proc, 'exit')`;
/// - a kill failure is tolerated only when `wait()` still confirms the
///   process is gone (the JS early-return for `exitCode !== null`), which
///   also covers a child that exited on its own between map lookup and
///   kill; anything else surfaces the Electron-era error message.
///
/// The Electron handler aborted the activity lifetime on process exit; here
/// the fake process and the Rich Presence task are alternatives rather than
/// companions, so the token for `key` (if any) is cancelled unconditionally
/// after the child teardown, mirroring `activityLifetime.abort()`.
async fn stop_one(
    key: &str,
    running: &RunningProcesses,
    rpc_cancellations: &RpcCancellations,
) -> Result<()> {
    let child_opt = running.lock().unwrap().remove(key);
    let outcome = match child_opt {
        Some(mut child) => stop_child(&mut child, key).await,
        None => Ok(()),
    };
    // Requirement 6.6: abort the Rich Presence IPC task for this game.
    if let Some(token) = rpc_cancellations.lock().unwrap().remove(key) {
        token.cancel();
    }
    outcome
}

/// Kill `child` and confirm it has really exited, with the Electron-era
/// error messages on failure.
async fn stop_child(child: &mut Child, key: &str) -> Result<()> {
    if child.kill().await.is_err() {
        // Maybe it already exited on its own; confirm via wait.
        if child.wait().await.is_err() {
            return Err(AppError::App(format!(
                "Windows could not stop the game process (gameKey: {key})."
            )));
        }
        return Ok(());
    }
    if child.wait().await.is_err() {
        return Err(AppError::App(format!(
            "The game process did not exit after being stopped (gameKey: {key})."
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Rich Presence launch branch (Requirements 6.1, 6.6)
// ---------------------------------------------------------------------------

/// Frontend event carrying the outcome of a Rich Presence publication.
/// Mirrors the Electron `launcher/presence` payload `{ name, message }`.
const PRESENCE_EVENT: &str = "launcher://presence";

/// What the Rich Presence branch decided for a launch attempt.
#[derive(Debug)]
pub enum RpcLaunchOutcome {
    /// The game has catalog executables (or is absent from the cache), so
    /// the caller must fall through to the fake-exe launch path.
    NotRpc,
    /// The launch was handled over Rich Presence. `published` is false when
    /// the catalog entry's application id is malformed — the presence error
    /// has already been reported and nothing is running.
    Handled { game_key: String, published: bool },
}

/// AppHandle-free decision of whether a launch goes down the Rich Presence
/// path, kept separate from [`spawn_rpc_activity`] so the branch logic is
/// unit-testable without a Tauri application handle.
#[derive(Debug)]
enum RpcPlan {
    /// Fall through to the fake-exe path.
    NotRpc,
    /// Publish an activity for this game.
    Publish {
        client_id: String,
        artwork_url: Option<String>,
        display_name: String,
    },
    /// The catalog entry exists but its application id is not a valid
    /// Discord snowflake; the presence error must be reported instead.
    InvalidClientId { display_name: String },
}

/// Whether `value` is a Discord application id: 17–20 ASCII digits,
/// mirroring the Electron `/^\d{17,20}$/` check guarding the RPC branch.
fn is_discord_app_id(value: &str) -> bool {
    let len = value.chars().count();
    (17..=20).contains(&len) && value.chars().all(|c| c.is_ascii_digit())
}

/// Display name used for a Rich Presence activity: the game's saved name,
/// else the exe file name, else "Game" — the same fallback chain as
/// [`display_name_for`], applied to the stored relative exe path.
fn rpc_display_name(game: &GameRef) -> String {
    if !game.name.is_empty() {
        return game.name.clone();
    }
    let file = game.exe.rsplit(['/', '\\']).next().unwrap_or("");
    if !file.is_empty() {
        return file.to_string();
    }
    "Game".to_string()
}

/// Payload of a `launcher://presence` event: `{ name, message }`.
fn presence_payload(name: &str, message: &str) -> serde_json::Value {
    serde_json::json!({ "name": name, "message": message })
}

/// Decide how `game` relates to the Rich Presence path using the catalog
/// cache (Requirement 6.1): a catalog entry whose Windows executables list
/// is empty is a new-mechanism game detected via Rich Presence, so an
/// activity must be published instead of spawning a fake exe. Entries with
/// executables, and app ids absent from the catalog, fall through to the
/// fake-exe path — exactly the `catalogGame?.executables.length === 0` gate
/// in `startGameProcess` (`electron/src/main.js`).
fn plan_rpc_launch(cache: &DatabaseCache, game: &GameRef) -> RpcPlan {
    let Some(app) = cache.games.iter().find(|entry| entry.id == game.app_id) else {
        return RpcPlan::NotRpc;
    };
    if !app.executables.is_empty() {
        return RpcPlan::NotRpc;
    }

    let display_name = rpc_display_name(game);
    if !is_discord_app_id(&app.id) {
        // Mirrors the Electron "Invalid Discord application ID." report.
        return RpcPlan::InvalidClientId { display_name };
    }
    RpcPlan::Publish {
        client_id: app.id.clone(),
        artwork_url: app.artwork_url.clone(),
        display_name,
    }
}

/// Launch a new-mechanism game over Discord's Rich Presence IPC
/// (Requirement 6.1): look the game up in the catalog cache, and when its
/// executables list is empty, register a [`CancellationToken`] keyed by the
/// gameKey and spawn a detached Tokio task that publishes the activity.
/// The task reports its outcome through a `launcher://presence` event —
/// `{ name, message }` carrying either "Discord accepted the Rich Presence
/// update." or the failure message (Requirement 6.4 reports reach the
/// frontend the same way) — and suppresses that report when the token was
/// cancelled first, mirroring the Electron `signal.aborted` guard around
/// `report`. `stop_game` cancels the token to abort the IPC connection
/// (Requirement 6.6). Returns [`RpcLaunchOutcome::NotRpc`] when the game is
/// not a Rich Presence game, leaving the fake-exe path in charge.
pub fn spawn_rpc_activity(
    game: &GameRef,
    app_handle: &AppHandle,
    db_cache: &Mutex<DatabaseCache>,
    rpc_cancels: &RpcCancellations,
) -> Result<RpcLaunchOutcome> {
    let game_key = game.game_key();

    // Make sure the catalog cache is populated from disk before consulting
    // it (port of the `ensureDatabaseCache` call in `startGameProcess`).
    crate::game_db::ensure_cache(app_handle, db_cache)?;

    let plan = {
        let cache = db_cache
            .lock()
            .map_err(|_| AppError::App("Database cache lock poisoned.".to_string()))?;
        plan_rpc_launch(&cache, game)
    };

    match plan {
        RpcPlan::NotRpc => Ok(RpcLaunchOutcome::NotRpc),
        RpcPlan::InvalidClientId { display_name } => {
            let _ = app_handle.emit(
                PRESENCE_EVENT,
                presence_payload(&display_name, "Invalid Discord application ID."),
            );
            Ok(RpcLaunchOutcome::Handled {
                game_key,
                published: false,
            })
        }
        RpcPlan::Publish {
            client_id,
            artwork_url,
            display_name,
        } => {
            // Register the cancellation token before spawning so `stop_game`
            // can abort the publication at any point of its lifetime.
            let token = CancellationToken::new();
            rpc_cancels
                .lock()
                .map_err(|_| AppError::App("RPC cancellation lock poisoned.".to_string()))?
                .insert(game_key.clone(), token.clone());

            let args = ActivityArgs {
                client_id,
                pid: std::process::id(),
                name: display_name.clone(),
                artwork_url,
            };
            let handle = app_handle.clone();
            tokio::spawn(async move {
                let message =
                    match publish_discord_activity(args, &token).await {
                        Ok(()) => "Discord accepted the Rich Presence update.".to_string(),
                        Err(error) => error.to_string(),
                    };
                // Requirement 6.6: a stop that cancelled the token owns the
                // outcome reporting, exactly like the Electron `report` guard.
                if !token.is_cancelled() {
                    let _ = handle.emit(PRESENCE_EVENT, presence_payload(&display_name, &message));
                }
            });

            Ok(RpcLaunchOutcome::Handled {
                game_key,
                published: true,
            })
        }
    }
}


// ---------------------------------------------------------------------------
// Sidecar resolution (Requirement 4.5)
// ---------------------------------------------------------------------------

/// Base name of the sidecar binary registered via `bundle.externalBin`
/// (see `kiro/notes/sidecar-build-notes.md`).
const FAKE_WINDOW_BASE: &str = "fake-window";
/// Prefix of every triple-suffixed install name (`fake-window-<triple>`).
const FAKE_WINDOW_PREFIX: &str = "fake-window-";
/// Env-var override pointing straight at the sidecar binary (dev override).
const FAKE_WINDOW_EXE_ENV: &str = "FAKE_WINDOW_EXE";

/// Extension sidecar file names carry on the current platform: `.exe` on
/// Windows, none elsewhere (the Linux install name is bare
/// `fake-window-x86_64-unknown-linux-gnu`).
#[cfg(target_os = "windows")]
fn sidecar_extension() -> &'static str {
    ".exe"
}
#[cfg(not(target_os = "windows"))]
fn sidecar_extension() -> &'static str {
    ""
}

/// Install name of the sidecar for a given target triple, following the
/// Tauri v2 bundler convention (`base-<triple>.exe` on Windows,
/// `base-<triple>` elsewhere).
fn suffixed_sidecar_name(triple: &str) -> String {
    format!("{}-{}{}", FAKE_WINDOW_BASE, triple, sidecar_extension())
}

/// Bare (non-suffixed) sidecar name, used as a dev fallback.
fn bare_sidecar_name() -> String {
    format!("{}{}", FAKE_WINDOW_BASE, sidecar_extension())
}

/// Best-effort compile-time target triple of this build. Used only to
/// construct the expected install name; the directory scan in
/// [`find_sidecar_in_dir`] covers triples this cannot express (e.g. an
/// `x86_64-pc-windows-msvc` dev build vs the `-gnu` cross-compiled bundle).
fn current_target_triple() -> &'static str {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "x86_64-pc-windows-gnu"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "x86_64-unknown-linux-gnu"
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
    )))]
    {
        "unknown"
    }
}

/// Whether a directory entry name looks like a sidecar install file for the
/// current platform: it must start with `fake-window-` and carry the
/// platform's sidecar extension (`.exe` on Windows; extension-less
/// otherwise, matching the bundler's Linux install name).
fn is_sidecar_file_name(name: &str) -> bool {
    if !name.starts_with(FAKE_WINDOW_PREFIX) {
        return false;
    }
    if cfg!(target_os = "windows") {
        name.ends_with(".exe")
    } else {
        !name.contains('.')
    }
}

/// Look for the fake-window sidecar inside one directory.
///
/// Resolution order within the directory:
/// 1. the exact triple-suffixed install name for this build's target triple,
/// 2. any other `fake-window-<triple>` install name (platform-correct
///    extension) — this catches triple mismatches such as an msvc dev
///    executable resolving a `-gnu` cross-compiled bundle,
/// 3. the bare `fake-window(.exe)` dev fallback name.
pub(crate) fn find_sidecar_in_dir(dir: &Path) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }

    // 1. Exact expected install name.
    let suffixed = dir.join(suffixed_sidecar_name(current_target_triple()));
    if suffixed.is_file() {
        return Some(suffixed);
    }

    // 2. Any other triple-suffixed install name; sort for determinism.
    let mut matches: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_sidecar_file_name(&name) && entry.path().is_file() {
                matches.push(entry.path());
            }
        }
    }
    if !matches.is_empty() {
        matches.sort();
        return Some(matches.remove(0));
    }

    // 3. Bare dev fallback.
    let bare = dir.join(bare_sidecar_name());
    if bare.is_file() {
        return Some(bare);
    }

    None
}

/// Locate the fake-window sidecar binary.
///
/// Resolution order:
/// 1. `FAKE_WINDOW_EXE` env var (dev override) — used only when the file it
///    names actually exists; if it names a missing file the search fails
///    immediately with a message pointing at the override, since a stale
///    override should not silently fall through to a possibly wrong binary.
/// 2. Directory of the running executable — Tauri installs `externalBin`
///    sidecars next to the main executable with their triple-suffixed name,
///    and `tauri dev` copies them next to the dev binary the same way.
/// 3. Resource directory — extra fallback for bundles that relocate
///    auxiliary binaries there.
/// 4. `AppError::App` if nothing found (Requirement 4.5); no spawn must be
///    attempted by callers in that case.
pub fn find_fake_window_binary(app_handle: &AppHandle) -> Result<PathBuf> {
    if let Ok(path) = std::env::var(FAKE_WINDOW_EXE_ENV) {
        let p = PathBuf::from(&path);
        if p.is_file() {
            return Ok(p);
        }
        return Err(AppError::App(format!(
            "{} is set but does not point to an existing file: {}",
            FAKE_WINDOW_EXE_ENV, path
        )));
    }

    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            dirs.push(dir.to_path_buf());
        }
    }
    // A resource-dir lookup failure is not fatal: the executable's own
    // directory is the primary location for externalBin sidecars.
    if let Ok(resource_dir) = app_handle.path().resource_dir() {
        dirs.push(resource_dir);
    }

    for dir in &dirs {
        if let Some(found) = find_sidecar_in_dir(dir) {
            return Ok(found);
        }
    }

    let searched = if dirs.is_empty() {
        "(no search directories resolved)".to_string()
    } else {
        dirs.iter()
            .map(|d| d.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    Err(AppError::App(format!(
        "Could not find the fake-window binary (searched: {}). Build the sidecar and copy it \
         to its triple-suffixed name as described in kiro/notes/sidecar-build-notes.md, or set \
         the {} env var to its path.",
        searched, FAKE_WINDOW_EXE_ENV
    )))
}

// ---------------------------------------------------------------------------
// Fake-exe materialisation (Requirements 4.1, 11.3, 11.4)
// ---------------------------------------------------------------------------

/// Whether `fname_lower` (an already-lowercased directory-entry name) is the
/// sidecar binary's own install name, which the sibling-copy loop must skip:
/// the main binary is copied separately under the game's exe filename.
/// Port of the `fileName === basename(dummySourceExe)` skip in
/// `ensureFakeExeForGame` (`electron/src/main.js`).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn is_main_sidecar_file(fname_lower: &str, main_lower: &str) -> bool {
    !main_lower.is_empty() && fname_lower == main_lower
}

/// Whether `fname_lower` names a runtime sibling of the sidecar binary: any
/// file sharing its stem (`fake-window.deps.json`,
/// `fake-window.runtimeconfig.json`, native DLLs, …). The caller lowercases
/// both inputs, mirroring the JS `fileName.toLowerCase().startsWith(dummyBase
/// + '.')` check in `ensureFakeExeForGame`. A bare `fake-window` (no `.`
/// after the stem) does not match.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn is_same_stem_sibling(fname_lower: &str, stem_lower: &str) -> bool {
    !stem_lower.is_empty() && fname_lower.starts_with(&format!("{stem_lower}."))
}

/// Copy the sidecar binary and its same-stem runtime siblings into the
/// game's folder, renaming the binary itself to the game's exe filename.
///
/// Windows-only body of [`ensure_fake_exe`]; idempotent at the file level —
/// destination files that already exist are left untouched.
/// Requirement 4.1.
#[cfg(target_os = "windows")]
async fn copy_fake_exe_into_place(source_exe: &Path, dest_exe: &Path) -> Result<()> {
    let game_folder = dest_exe
        .parent()
        .ok_or_else(|| AppError::App("Invalid destination path.".to_string()))?;
    // The stored exe may be a relative path (`apex/r5apex.exe`), so the
    // destination folder itself may be nested: create every missing level.
    tokio::fs::create_dir_all(game_folder).await?;

    let source_dir = source_exe.parent().ok_or_else(|| {
        AppError::App("Could not resolve the sidecar directory.".to_string())
    })?;
    let main_lower = source_exe
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let stem_lower = source_exe
        .file_stem()
        .and_then(std::ffi::OsStr::to_str)
        .map(str::to_lowercase)
        .unwrap_or_else(|| FAKE_WINDOW_BASE.to_string());

    let mut read_dir = tokio::fs::read_dir(source_dir).await?;
    while let Some(entry) = read_dir.next_entry().await? {
        let fname = entry.file_name();
        let fname_lower = fname.to_string_lossy().to_lowercase();

        // The main binary is copied last, under the game's own filename.
        if is_main_sidecar_file(&fname_lower, &main_lower) {
            continue;
        }
        if !is_same_stem_sibling(&fname_lower, &stem_lower) {
            continue;
        }
        // Never overwrite a sibling that a previous launch already placed.
        let dest = game_folder.join(&fname);
        if dest.exists() {
            continue;
        }
        // Only regular files are copied; same-stem directories are ignored.
        let is_file = entry
            .metadata()
            .await
            .map(|meta| meta.is_file())
            .unwrap_or(false);
        if !is_file {
            continue;
        }
        tokio::fs::copy(entry.path(), &dest).await?;
    }

    if !dest_exe.exists() {
        tokio::fs::copy(source_exe, dest_exe).await?;
    }
    Ok(())
}

/// Ensure a fake executable exists at
/// `<userData>/games/<appId>/<exe>` and return that destination path.
///
/// Port of `ensureFakeExeForGame` in `electron/src/main.js`:
/// - the destination path is validated exactly like
///   [`crate::library::game_exe_destination`] (Windows path validators,
///   `.exe` name check, "Invalid executable path." on failure);
/// - on Windows, when the destination exe is missing, the bundled
///   fake-window sidecar and its same-stem sibling files are copied next to
///   it and the sidecar itself is renamed to the game's exe filename
///   (Requirement 4.1);
/// - on Linux nothing is copied or spawned at all — the RPC path is used
///   instead and this function is a compile-time no-op that only returns
///   the destination path (Requirements 11.3, 11.4).
///
/// Requirement 4.5 callers must resolve the sidecar through
/// [`find_fake_window_binary`] first when they need a spawn target.
pub async fn ensure_fake_exe(game: &GameRef, app_handle: &AppHandle) -> Result<PathBuf> {
    let app_data = app_handle
        .path()
        .app_data_dir()
        .map_err(|e| AppError::App(format!("Could not resolve the app data directory: {e}")))?;

    let dest_exe = crate::library::game_exe_destination(&app_data, &game.app_id, &game.exe)?;

    #[cfg(not(target_os = "windows"))]
    {
        // Linux: no fake-exe copy, ever (Requirements 11.3, 11.4). Presence
        // is published over Rich Presence IPC instead of via a process.
        return Ok(dest_exe);
    }

    #[cfg(target_os = "windows")]
    {
        if dest_exe.exists() {
            return Ok(dest_exe);
        }

        let source_exe = find_fake_window_binary(app_handle)?;
        copy_fake_exe_into_place(&source_exe, &dest_exe).await?;
        Ok(dest_exe)
    }
}

// ---------------------------------------------------------------------------
// Fake-process spawn (Requirements 4.2, 4.3, 4.4, 4.7, 4.8)
// ---------------------------------------------------------------------------

/// Exit-watcher poll interval. Every lock on the running map is held only
/// for a non-awaiting instant, so `stop_game` (task 4.5) can always reach
/// the child to kill it while the watcher runs.
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Pending-launch re-check interval used by deduplicated callers, and the
/// resolution of the safety cap on how long such a caller may wait.
const PENDING_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// Longest a deduplicated caller waits for an in-flight launch whose owner
/// disappeared without cleaning up (e.g. after a panic); afterwards it falls
/// through and reports the current process state instead of hanging.
const PENDING_WAIT_CAP: Duration = Duration::from_secs(60);

/// The fake window's title: the game's display name when present, else the
/// exe file name, matching `String(game.name || path.basename(exePath))` in
/// `startGameProcess` (`electron/src/main.js`). Requirement 4.2.
fn display_name_for(game_name: &str, exe_path: &Path) -> String {
    if !game_name.is_empty() {
        return game_name.to_string();
    }
    exe_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Game".to_string())
}

/// Wake any waiters registered on the pending launch for `game_key` and drop
/// the entry, marking the launch as no longer in flight (Requirements 4.7,
/// 4.8). Returns whether an entry was removed. Waiters do not rely on the
/// wake alone — see [`wait_for_pending_to_clear`] for the race rationale.
fn notify_and_remove_pending(pending: &PendingLaunches, game_key: &str) -> bool {
    let mut map = pending.lock().unwrap();
    match map.remove(game_key) {
        Some(notify) => {
            notify.notify_waiters();
            true
        }
        None => false,
    }
}

/// Block until no launch is pending for `game_key`, or until
/// [`PENDING_WAIT_CAP`] elapses. Polls the map rather than depending only
/// on `Notify::notified()`: `notify_waiters` wakes only futures already
/// registered, so a completion landing between this waiter's map check and
/// its first poll of the `notified()` future would be lost and the waiter
/// would block forever.
async fn wait_for_pending_to_clear(pending: &PendingLaunches, game_key: &str) {
    let deadline = tokio::time::Instant::now() + PENDING_WAIT_CAP;
    while pending.lock().unwrap().contains_key(game_key) {
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(PENDING_POLL_INTERVAL).await;
    }
}

/// Remove the running entry only when it still refers to the watched pid, so
/// the exit watcher of an older launch can never delete a newer relaunch's
/// registration. Requirement 4.4.
fn remove_running_entry(
    running: &RunningProcesses,
    game_key: &str,
    pid: Option<u32>,
) -> bool {
    let mut map = running.lock().unwrap();
    match map.get(game_key) {
        Some(child) if pid.is_none() || child.id() == pid => {
            map.remove(game_key);
            true
        }
        _ => false,
    }
}

/// Watch the child registered under `game_key` (identified by `pid`) until
/// it exits for any reason, then remove the entry. The `Child` stays owned
/// by the running map so `stop_game` can still kill it; exit detection uses
/// `try_wait` inside short-lived critical sections because a
/// `std::sync::Mutex` guard may not be held across an `.await` inside a
/// `tokio::spawn`ed future. Requirement 4.4.
async fn await_child_exit(running: &RunningProcesses, game_key: &str, pid: Option<u32>) {
    loop {
        let exited = {
            let mut map = running.lock().unwrap();
            match map.get_mut(game_key) {
                Some(child) if pid.is_none() || child.id() == pid => match child.try_wait() {
                    Ok(Some(_)) | Err(_) => true,
                    Ok(None) => false,
                },
                // Entry missing or replaced by a newer launch: nothing to reap.
                _ => true,
            }
        };
        if exited {
            break;
        }
        tokio::time::sleep(EXIT_POLL_INTERVAL).await;
    }
    remove_running_entry(running, game_key, pid);
}

/// Spawn the fake game process. Port of `startGameProcess` plus the
/// `launcher/launchGame` handler in `electron/src/main.js`:
///
/// - validates that a saved executable exists ("Choose a saved executable
///   first." on failure);
/// - deduplicates concurrent launches for the same gameKey through
///   `PendingLaunches`: a second caller waits for the in-flight launch and
///   reports the resulting process state instead of spawning twice
///   (Requirements 4.7, 4.8);
/// - reports an already-running game as `alreadyRunning` without respawning;
/// - routes catalog games whose executables list is empty to the Rich
///   Presence branch ([`spawn_rpc_activity`]): a detached Tokio task
///   publishes the activity and reports the outcome via
///   `launcher://presence`, with a cancellation token registered so
///   `stop_game` aborts it (Requirements 6.1, 6.6);
/// - materialises the fake exe via [`ensure_fake_exe`] (Requirement 4.1);
/// - spawns the fake-window sidecar with the game's display name as its only
///   argument, detached stdio and the game folder as working directory,
///   mirroring the Electron `spawn(exePath, [displayName], { cwd, stdio:
///   'ignore' })` call (Requirement 4.2);
/// - registers the child in `RunningProcesses` so the UI and `stop_game` see
///   it as running (Requirement 4.3);
/// - spawns a Tokio task that watches for exit, removes the registration,
///   and emits `launcher://game-exited` with a `{ gameKey }` payload so the
///   UI reflects the game as stopped (Requirement 4.4);
/// - on Linux, never spawns a fake exe at all: the launch_game command
///   (task 6.4) routes Linux launches to the Rich Presence path, and this
///   guard keeps Requirement 11.4 true even if that dispatch changes
///   (Requirements 11.3, 11.4).
///
/// Runtime failures (missing sidecar, failed spawn) are returned as
/// `ok: false` results carrying an `error` field, exactly like the Electron
/// handler's catch block, so the frontend logs them instead of treating them
/// as command rejections.
pub async fn spawn_game(
    game: GameRef,
    app_handle: AppHandle,
    running: tauri::State<'_, RunningProcesses>,
    pending: tauri::State<'_, PendingLaunches>,
    db_cache: tauri::State<'_, Mutex<DatabaseCache>>,
    rpc_cancels: tauri::State<'_, RpcCancellations>,
) -> Result<LaunchResult> {
    let game_key = game.game_key();
    if game_key.is_empty() || game.exe.is_empty() {
        return Err(AppError::App(
            "Choose a saved executable first.".to_string(),
        ));
    }

    // Deduplication (Requirements 4.7, 4.8): when a launch for this gameKey
    // is already in flight, wait for it and report the outcome it produced.
    let in_flight = {
        let mut pend = pending.lock().unwrap();
        match pend.get(&game_key).cloned() {
            Some(notify) => Some(notify),
            None => {
                pend.insert(game_key.clone(), Arc::new(Notify::new()));
                None
            }
        }
    };
    if let Some(_notify) = in_flight {
        wait_for_pending_to_clear(&pending, &game_key).await;
        // A launch counts as running when either a fake process or a live
        // Rich Presence token is registered for the gameKey.
        let is_running = running.lock().unwrap().contains_key(&game_key)
            || rpc_cancels.lock().unwrap().contains_key(&game_key);
        // already_running mirrors whatever the in-flight launch achieved, so
        // the frontend neither re-logs "Process started" nor clears state.
        return Ok(LaunchResult {
            ok: true,
            exe_path: String::new(),
            game_key,
            running: is_running,
            already_running: Some(is_running),
            error: None,
        });
    }

    // Already running (Requirement 4.3): a registered child counts as
    // running, and so does a live Rich Presence token for the same gameKey
    // (Requirement 6.1); the exit watcher owns child removal and
    // `stop_game` owns token removal, so map presence is authoritative.
    if running.lock().unwrap().contains_key(&game_key)
        || rpc_cancels.lock().unwrap().contains_key(&game_key)
    {
        notify_and_remove_pending(&pending, &game_key);
        return Ok(LaunchResult {
            ok: true,
            exe_path: String::new(),
            game_key,
            running: true,
            already_running: Some(true),
            error: None,
        });
    }

    // Rich Presence branch (Requirement 6.1): catalog games whose
    // executables list is empty publish presence over Discord IPC instead of
    // spawning a fake process. It sits ahead of the platform guard so
    // zero-executable games launch on Linux too, ahead of task 6.4's
    // dispatch for games that do have executables.
    if let RpcLaunchOutcome::Handled {
        game_key: rpc_key,
        published,
    } = spawn_rpc_activity(
        &game,
        &app_handle,
        db_cache.inner(),
        rpc_cancels.inner(),
    )? {
        notify_and_remove_pending(&pending, &game_key);
        return Ok(LaunchResult {
            // A malformed application id was reported through the presence
            // event; surface it as a failed launch like the Electron path.
            ok: published,
            exe_path: String::new(),
            game_key: rpc_key,
            running: published,
            already_running: None,
            error: if published {
                None
            } else {
                Some("Invalid Discord application ID.".to_string())
            },
        });
    }

    #[cfg(not(target_os = "windows"))]
    {
        // Linux: no fake exe is ever spawned (Requirement 11.4); presence is
        // published over Rich Presence IPC by the launch_game command.
        // `game_key` is cloned (not moved) so the fake-exe path below still
        // type-checks on this target even though it is unreachable here.
        return Ok(LaunchResult {
            ok: false,
            exe_path: String::new(),
            game_key: game_key.clone(),
            running: false,
            already_running: None,
            error: Some(
                "Fake game processes are only supported on Windows; this platform uses \
                 Discord Rich Presence instead."
                    .to_string(),
            ),
        });
    }

    // Materialise the fake exe (no-op copy-wise outside Windows).
    let exe_path = match ensure_fake_exe(&game, &app_handle).await {
        Ok(path) => path,
        Err(e) => {
            notify_and_remove_pending(&pending, &game_key);
            return Ok(LaunchResult {
                ok: false,
                exe_path: String::new(),
                game_key,
                running: false,
                already_running: None,
                error: Some(e.to_string()),
            });
        }
    };
    let exe_path_str = exe_path.to_string_lossy().into_owned();

    // Spawn with the display name as the sole argument (Requirement 4.2).
    let display_name = display_name_for(&game.name, &exe_path);
    let mut cmd = tokio::process::Command::new(&exe_path);
    cmd.arg(&display_name)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(folder) = exe_path.parent() {
        cmd.current_dir(folder);
    }

    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            notify_and_remove_pending(&pending, &game_key);
            return Ok(LaunchResult {
                ok: false,
                exe_path: exe_path_str,
                game_key,
                running: false,
                already_running: None,
                error: Some(e.to_string()),
            });
        }
    };
    let pid = child.id();

    // Register before spawning the watcher so stop/get-running commands can
    // observe the child for its whole lifetime (Requirement 4.3).
    running.lock().unwrap().insert(game_key.clone(), child);

    // Exit watcher: reaps the registration and tells the frontend the game
    // stopped (Requirement 4.4).
    {
        let key = game_key.clone();
        let handle = app_handle.clone();
        tokio::spawn(async move {
            let running_state = handle.state::<RunningProcesses>();
            await_child_exit(&running_state, &key, pid).await;
            notify_and_remove_pending(&handle.state::<PendingLaunches>(), &key);
            let _ = handle.emit(
                "launcher://game-exited",
                serde_json::json!({ "gameKey": key }),
            );
        });
    }

    notify_and_remove_pending(&pending, &game_key);

    Ok(LaunchResult {
        ok: true,
        exe_path: exe_path_str,
        game_key,
        running: true,
        already_running: None,
        error: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game_db::{AppExecutable, DatabaseCache, DetectableApp};
    use crate::search::index_game_name;

    /// Fresh temp directory, best-effort removed on drop so repeated test
    /// runs do not collide.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "dfgl-launcher-{}-{}",
                std::process::id(),
                tag
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }

        fn touch(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, b"stub").unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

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

    #[test]
    fn stop_result_omits_absent_game_key_when_serialised() {
        // **Validates: Requirement 4.6**
        // Stop-all payloads carry no gameKey, matching the Electron
        // `{ ok: true, stoppedAll: true }` shape (camelCase keys otherwise).
        let stop = StopResult {
            ok: true,
            stopped: false,
            game_key: None,
        };
        let json = serde_json::to_string(&stop).unwrap();
        assert!(json.contains("\"stopped\""));
        assert!(!json.contains("\"gameKey\""));
    }

    // --- Process teardown (Requirement 4.6) ---

    /// A real child process that would stay alive for a long time on its
    /// own, so the tests exercise genuine kill-and-reap behaviour instead
    /// of mocks. Output is discarded so tests print nothing.
    fn sleeper_command() -> tokio::process::Command {
        #[cfg(target_os = "windows")]
        let mut cmd = {
            // `ping -n 30` keeps cmd.exe alive for ~30 seconds.
            let mut c = tokio::process::Command::new("cmd");
            c.arg("/C").arg("ping -n 30 127.0.0.1 -w 1000 > nul");
            c
        };
        #[cfg(not(target_os = "windows"))]
        let mut cmd = {
            let mut c = tokio::process::Command::new("sleep");
            c.arg("30");
            c
        };
        cmd.stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .stdin(std::process::Stdio::null());
        cmd
    }

    fn running_map() -> RunningProcesses {
        HashMap::new()
    }

    fn rpc_map() -> RpcCancellations {
        HashMap::new()
    }

    /// Catalog entry builder for Rich Presence branch tests.
    fn catalog_app(id: &str, name: &str, executables: Vec<AppExecutable>) -> DetectableApp {
        DetectableApp {
            id: id.to_string(),
            name: name.to_string(),
            executables,
            artwork_url: Some("https://cdn.example/icon.png".to_string()),
            search_name: index_game_name(name),
        }
    }

    fn exe_entry(name: &str) -> AppExecutable {
        AppExecutable {
            name: name.to_string(),
            is_launcher: false,
        }
    }

    fn catalog_cache(games: Vec<DetectableApp>) -> DatabaseCache {
        DatabaseCache {
            loaded: true,
            game_list_path: PathBuf::from("gamelist.json"),
            games,
        }
    }

    #[tokio::test]
    async fn stop_of_unknown_game_key_is_a_successful_no_op() {
        // **Validates: Requirement 4.6**
        // Stopping a game that is not running must succeed with
        // `stopped: false` and leave the tracked map untouched.
        let running = running_map();
        let rpc_cancels = rpc_map();
        running.lock().unwrap().insert(
            "1::other.exe".to_string(),
            sleeper_command().spawn().unwrap(),
        );

        let result = stop_game(Some("2::missing.exe".to_string()), &running, &rpc_cancels)
            .await
            .unwrap();

        assert!(result.ok);
        assert!(!result.stopped);
        assert_eq!(result.game_key.as_deref(), Some("2::missing.exe"));
        assert!(running.lock().unwrap().contains_key("1::other.exe"));

        // Cleanup for the tracker entry we inserted ourselves.
        stop_game(None, &running, &rpc_cancels).await.unwrap();
        assert!(running.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn stop_all_with_no_running_processes_reports_not_stopped() {
        // **Validates: Requirement 4.6**
        // Stop-all over an empty map is `ok: true, stopped: false`, with no
        // gameKey in the payload.
        let running = running_map();
        let rpc_cancels = rpc_map();

        let result = stop_game(None, &running, &rpc_cancels).await.unwrap();

        assert!(result.ok);
        assert!(!result.stopped);
        assert!(result.game_key.is_none());
        assert!(running.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn stop_game_kills_and_reaps_the_tracked_child() {
        // **Validates: Requirement 4.6**
        // A running child is terminated and its exit awaited before success
        // is reported, and the map entry is gone afterwards.
        let running = running_map();
        let rpc_cancels = rpc_map();
        running
            .lock()
            .unwrap()
            .insert("42::game.exe".to_string(), sleeper_command().spawn().unwrap());

        let started = std::time::Instant::now();
        let result = stop_game(Some("42::game.exe".to_string()), &running, &rpc_cancels)
            .await
            .unwrap();

        assert!(result.ok);
        assert!(result.stopped);
        assert_eq!(result.game_key.as_deref(), Some("42::game.exe"));
        assert!(running.lock().unwrap().is_empty());
        // The 30-second sleeper must have been killed, not waited out.
        assert!(started.elapsed() < std::time::Duration::from_secs(25));
    }

    #[tokio::test]
    async fn stop_all_kills_every_tracked_child() {
        // **Validates: Requirement 4.6**
        // A `None` gameKey stops every running process and reports that a
        // stop happened.
        let running = running_map();
        let rpc_cancels = rpc_map();
        for key in ["7::a.exe", "8::b.exe"] {
            running
                .lock()
                .unwrap()
                .insert(key.to_string(), sleeper_command().spawn().unwrap());
        }

        let started = std::time::Instant::now();
        let result = stop_game(None, &running, &rpc_cancels).await.unwrap();

        assert!(result.ok);
        assert!(result.stopped);
        assert!(result.game_key.is_none());
        assert!(running.lock().unwrap().is_empty());
        assert!(started.elapsed() < std::time::Duration::from_secs(25));
    }

    // --- Running-state queries (Requirements 4.3, 6.1, 3.6 guard) ---

    #[tokio::test]
    async fn running_keys_union_deduplicates_and_sorts_both_maps() {
        // **Validates: Requirements 4.3, 6.1, 10.8**
        // A key present as both a child and a Rich Presence token is listed
        // once, and presence-only keys (Linux/new-mechanism games) are
        // reported as running just like process-backed ones.
        let running = running_map();
        let rpc_cancels = rpc_map();
        running.lock().unwrap().insert(
            "9::b.exe".to_string(),
            sleeper_command().spawn().unwrap(),
        );
        rpc_cancels
            .lock()
            .unwrap()
            .insert("5::rpc.exe".to_string(), CancellationToken::new());
        rpc_cancels
            .lock()
            .unwrap()
            .insert("9::b.exe".to_string(), CancellationToken::new());

        let keys = running_game_keys(&running, &rpc_cancels);

        assert_eq!(keys, vec!["5::rpc.exe".to_string(), "9::b.exe".to_string()]);

        // Cleanup: cancel the presence token and stop the sleeper child.
        stop_game(None, &running, &rpc_cancels).await.unwrap();
        assert!(running.lock().unwrap().is_empty());
        assert!(rpc_cancels.lock().unwrap().is_empty());
    }

    #[test]
    fn running_keys_of_empty_maps_is_empty() {
        // **Validates: Requirement 4.3**
        let keys = running_game_keys(&running_map(), &rpc_map());
        assert!(keys.is_empty());
    }

    #[tokio::test]
    async fn game_counts_as_running_via_child_or_presence_token() {
        // **Validates: Requirements 3.6, 4.3, 6.1**
        // The delete guard must refuse entries backed by either a fake child
        // process or a live Rich Presence token, and never treat the empty
        // gameKey as running.
        let running = running_map();
        let rpc_cancels = rpc_map();

        assert!(!game_is_running(&running, &rpc_cancels, "1::g.exe"));
        assert!(!game_is_running(&running, &rpc_cancels, ""));

        rpc_cancels
            .lock()
            .unwrap()
            .insert("1::rpc.exe".to_string(), CancellationToken::new());
        assert!(game_is_running(&running, &rpc_cancels, "1::rpc.exe"));
        assert!(!game_is_running(&running, &rpc_cancels, "1::g.exe"));

        running.lock().unwrap().insert(
            "1::g.exe".to_string(),
            sleeper_command().spawn().unwrap(),
        );
        assert!(game_is_running(&running, &rpc_cancels, "1::g.exe"));

        // Cleanup.
        stop_game(None, &running, &rpc_cancels).await.unwrap();
        assert!(running.lock().unwrap().is_empty());
    }

    // --- Sidecar resolution (Requirement 4.5) ---

    #[test]
    fn sidecar_file_names_follow_platform_convention() {
        // **Validates: Requirements 4.5, 4.1**
        // Install names carry the platform's sidecar extension: `.exe` on
        // Windows, none elsewhere, for both triple-suffixed and bare names.
        let suffixed = suffixed_sidecar_name("x86_64-pc-windows-gnu");
        if cfg!(target_os = "windows") {
            assert_eq!(suffixed, "fake-window-x86_64-pc-windows-gnu.exe");
            assert_eq!(bare_sidecar_name(), "fake-window.exe");
        } else {
            assert_eq!(suffixed, "fake-window-x86_64-pc-windows-gnu");
            assert_eq!(bare_sidecar_name(), "fake-window");
        }
    }

    #[test]
    fn sidecar_scan_prefers_triple_suffixed_over_bare() {
        // **Validates: Requirements 4.5, 4.1**
        // A triple-suffixed install file (what the Tauri bundler places next
        // to the executable) wins over a bare dev binary in the same
        // directory, whatever triple suffix it carries.
        let dir = TempDir::new("prefers-suffixed");
        let suffixed = dir.touch(&suffixed_sidecar_name("x86_64-pc-windows-gnu"));
        let bare = dir.touch(&bare_sidecar_name());

        let found = find_sidecar_in_dir(&dir.0).expect("sidecar should resolve");
        assert_eq!(found, suffixed);
        assert_ne!(found, bare);
    }

    #[test]
    fn sidecar_scan_falls_back_to_bare_name() {
        // **Validates: Requirements 4.5**
        // Dev builds may lay down the binary without the triple rename.
        let dir = TempDir::new("bare-fallback");
        let bare = dir.touch(&bare_sidecar_name());

        let found = find_sidecar_in_dir(&dir.0).expect("sidecar should resolve");
        assert_eq!(found, bare);
    }

    #[test]
    fn sidecar_scan_accepts_foreign_triple_suffix() {
        // **Validates: Requirements 4.5**
        // The scan matches any `fake-window-<triple>` install name with the
        // platform-correct extension, so a triple mismatch (e.g. msvc build
        // resolving a -gnu bundle) still resolves.
        let dir = TempDir::new("foreign-triple");
        let foreign = dir.touch(&suffixed_sidecar_name("x86_64-pc-windows-msvc"));

        let found = find_sidecar_in_dir(&dir.0).expect("sidecar should resolve");
        assert_eq!(found, foreign);
    }

    #[test]
    fn sidecar_scan_ignores_unrelated_and_wrong_extension_files() {
        // **Validates: Requirements 4.5**
        // Only files with the sidecar base name and the platform-correct
        // extension count as candidates; anything else means "not found".
        let dir = TempDir::new("ignores-unrelated");
        dir.touch("readme.md");
        dir.touch("somegame.exe");
        dir.touch("fake-window-notes.txt");
        #[cfg(target_os = "windows")]
        dir.touch("fake-window"); // extension-less sidecar name is invalid here

        assert_eq!(find_sidecar_in_dir(&dir.0), None);
    }

    #[test]
    fn sidecar_scan_of_missing_directory_is_none() {
        // **Validates: Requirements 4.5**
        // Missing search directories must not panic or report a find.
        let dir = TempDir::new("missing-dir");
        let missing = dir.0.join("does-not-exist");
        assert_eq!(find_sidecar_in_dir(&missing), None);
    }

    // --- Fake-exe materialisation (Requirements 4.1, 11.3, 11.4) ---

    #[test]
    fn same_stem_sibling_classification_is_prefix_and_case_insensitive() {
        // **Validates: Requirement 4.1**
        // Sibling files share the sidecar's stem (callers lowercase names);
        // unrelated files and the stem without a following dot do not match.
        let stem = "fake-window";
        assert!(is_same_stem_sibling("fake-window.deps.json", stem));
        assert!(is_same_stem_sibling("fake-window.runtimeconfig.json", stem));
        assert!(is_same_stem_sibling("fake-window.dll", stem));
        // The main install name is a same-stem sibling too; the copy loop
        // filters it out separately via `is_main_sidecar_file`.
        assert!(is_same_stem_sibling("fake-window-x86_64-pc-windows-gnu.exe", stem));

        assert!(!is_same_stem_sibling("other.exe", stem));
        assert!(!is_same_stem_sibling("fakewindow.deps.json", stem));
        assert!(!is_same_stem_sibling("fake-window", stem));
        assert!(!is_same_stem_sibling("notes-about-fake-window.txt", stem));

        // Empty stem never classifies anything as a sibling.
        assert!(!is_same_stem_sibling("fake-window.deps.json", ""));
    }

    #[test]
    fn main_sidecar_file_detection_is_exact_name_match() {
        // **Validates: Requirement 4.1**
        // Only the sidecar's own install name is skipped by the sibling loop;
        // the empty guard keeps a nameless source from skipping everything.
        assert!(is_main_sidecar_file(
            "fake-window-x86_64-pc-windows-gnu.exe",
            "fake-window-x86_64-pc-windows-gnu.exe"
        ));
        assert!(!is_main_sidecar_file(
            "fake-window-x86_64-pc-windows-msvc.exe",
            "fake-window-x86_64-pc-windows-gnu.exe"
        ));
        assert!(!is_main_sidecar_file("fake-window.exe", ""));
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_copy_renames_exe_and_copies_only_same_stem_siblings() {
        // **Validates: Requirement 4.1**
        // The sidecar lands at the game's exe path under its own filename,
        // same-stem runtime files travel with it (case-insensitively), and
        // unrelated neighbours stay behind.
        let src_dir = TempDir::new("copy-src");
        let src_exe = src_dir.touch("fake-window-x86_64-pc-windows-gnu.exe");
        src_dir.touch("fake-window.deps.json");
        src_dir.touch("FAKE-WINDOW.runtimeconfig.json");
        src_dir.touch("unrelated.txt");
        src_dir.touch("other.exe");

        // Nested relative exe path: games/<appId>/apex/<game>.exe.
        let dst_root = TempDir::new("copy-dst");
        let dest_exe = dst_root
            .0
            .join("games")
            .join("123")
            .join("apex")
            .join("game.exe");

        copy_fake_exe_into_place(&src_exe, &dest_exe).await.unwrap();

        assert!(dest_exe.is_file());
        assert_eq!(
            std::fs::read(&dest_exe).unwrap(),
            std::fs::read(&src_exe).unwrap()
        );
        let game_folder = dest_exe.parent().unwrap();
        assert!(game_folder.join("fake-window.deps.json").is_file());
        // Sibling names are preserved verbatim, matching the Electron copy.
        assert!(game_folder.join("FAKE-WINDOW.runtimeconfig.json").is_file());
        assert!(!game_folder.join("unrelated.txt").exists());
        assert!(!game_folder.join("other.exe").exists());
        assert!(!game_folder
            .join("fake-window-x86_64-pc-windows-gnu.exe")
            .exists());
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_copy_never_overwrites_existing_destination_files() {
        // **Validates: Requirement 4.1**
        // Files placed by a previous launch must survive a later copy run —
        // the operation is idempotent at the file level, like the Electron
        // `existsSync` guards in `ensureFakeExeForGame`.
        let src_dir = TempDir::new("copy-src-keep");
        let src_exe = src_dir.touch("fake-window.exe");
        src_dir.touch("fake-window.deps.json");

        let dst_root = TempDir::new("copy-dst-keep");
        let dest_exe = dst_root.0.join("123").join("game.exe");
        let game_folder = dest_exe.parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&game_folder).unwrap();
        std::fs::write(game_folder.join("fake-window.deps.json"), b"existing").unwrap();
        std::fs::write(&dest_exe, b"already-there").unwrap();

        copy_fake_exe_into_place(&src_exe, &dest_exe).await.unwrap();

        assert_eq!(
            std::fs::read(game_folder.join("fake-window.deps.json")).unwrap(),
            b"existing"
        );
        assert_eq!(std::fs::read(&dest_exe).unwrap(), b"already-there");
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_copy_of_missing_source_exe_fails_without_creating_dest() {
        // **Validates: Requirements 4.1, 4.5**
        // A source exe that does not exist makes the copy fail with an
        // `AppError` instead of panicking or leaving a partial destination.
        let src_dir = TempDir::new("copy-src-gone");
        let src_exe = src_dir.0.join("fake-window.exe"); // never created
        let dst_root = TempDir::new("copy-dst-gone");
        let dest_exe = dst_root.0.join("123").join("game.exe");

        assert!(copy_fake_exe_into_place(&src_exe, &dest_exe).await.is_err());
        assert!(!dest_exe.exists());
    }

    // --- Spawn-path helpers (Requirements 4.2, 4.3, 4.4, 4.7, 4.8) ---

    #[test]
    fn display_name_prefers_game_name_then_exe_file_name_then_default() {
        // **Validates: Requirement 4.2**
        // The fake window's title argument is the game's display name; a
        // nameless entry falls back to the exe file name, and a pathless
        // reference to "Game", mirroring startGameProcess.
        assert_eq!(
            display_name_for("Apex Legends", Path::new("C:/games/1/r5apex.exe")),
            "Apex Legends"
        );
        assert_eq!(
            display_name_for("", Path::new("C:/games/1/r5apex.exe")),
            "r5apex.exe"
        );
        assert_eq!(display_name_for("", Path::new("r5apex.exe")), "r5apex.exe");
        assert_eq!(display_name_for("", Path::new("")), "Game");
    }

    #[test]
    fn pending_launch_cleanup_removes_entry_and_is_idempotent() {
        // **Validates: Requirements 4.7, 4.8**
        // Completing a launch drops the pending entry so later calls start a
        // fresh launch; cleaning up again after a relaunch never removes an
        // entry it does not own.
        let pending = PendingLaunches::new(HashMap::new());
        let key = "1::g.exe".to_string();

        assert!(!notify_and_remove_pending(&pending, &key));

        pending
            .lock()
            .unwrap()
            .insert(key.clone(), Arc::new(Notify::new()));
        assert!(pending.lock().unwrap().contains_key(&key));

        assert!(notify_and_remove_pending(&pending, &key));
        assert!(!pending.lock().unwrap().contains_key(&key));
        assert!(!notify_and_remove_pending(&pending, &key));
    }

    #[tokio::test]
    async fn pending_launch_wait_returns_once_entry_is_removed() {
        // **Validates: Requirements 4.7, 4.8**
        // A deduplicated caller stops waiting as soon as the in-flight entry
        // disappears; with no entry at all it returns immediately.
        let pending = PendingLaunches::new(HashMap::new());
        let key = "1::g.exe".to_string();

        wait_for_pending_to_clear(&pending, &key).await;

        pending
            .lock()
            .unwrap()
            .insert(key.clone(), Arc::new(Notify::new()));

        let waiter = wait_for_pending_to_clear(&pending, &key);
        let remover = async {
            tokio::time::sleep(Duration::from_millis(80)).await;
            notify_and_remove_pending(&pending, &key);
        };
        tokio::join!(waiter, remover);

        assert!(!pending.lock().unwrap().contains_key(&key));
    }

    #[cfg(target_os = "windows")]
    fn quick_exit_command() -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("cmd");
        cmd.args(["/C", "exit", "0"]);
        cmd
    }

    #[cfg(not(target_os = "windows"))]
    fn quick_exit_command() -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "exit 0"]);
        cmd
    }

    fn spawn_quick_exit() -> Child {
        let mut cmd = quick_exit_command();
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.spawn().unwrap()
    }

    #[tokio::test]
    async fn exit_watcher_removes_running_entry_when_process_exits() {
        // **Validates: Requirements 4.3, 4.4**
        // When the fake process exits by itself, the watcher reaps the
        // running-process registration so the game stops counting as running.
        let child = spawn_quick_exit();
        let pid = child.id();
        let running = RunningProcesses::new(HashMap::new());
        let key = "1::g.exe".to_string();
        running.lock().unwrap().insert(key.clone(), child);

        await_child_exit(&running, &key, pid).await;

        assert!(!running.lock().unwrap().contains_key(&key));
    }

    #[tokio::test]
    async fn exit_watcher_never_removes_a_newer_registration() {
        // **Validates: Requirements 4.3, 4.4**
        // A watcher that finishes late must not delete a registration it
        // does not own: a mismatched pid leaves the map entry in place, and
        // only a watch with the entry's real pid reaps it.
        let child = spawn_quick_exit();
        let running = RunningProcesses::new(HashMap::new());
        let key = "1::g.exe".to_string();
        running.lock().unwrap().insert(key.clone(), child);

        await_child_exit(&running, &key, Some(u32::MAX)).await;
        assert!(running.lock().unwrap().contains_key(&key));

        let real_pid = running
            .lock()
            .unwrap()
            .get(&key)
            .and_then(|child| child.id())
            .unwrap();
        await_child_exit(&running, &key, Some(real_pid)).await;
        assert!(!running.lock().unwrap().contains_key(&key));
    }

    // --- Rich Presence launch branch (Requirements 6.1, 6.6) ---

    #[test]
    fn rpc_plan_targets_catalog_games_without_executables() {
        // **Validates: Requirement 6.1**
        // A catalog entry with an empty executables list routes the launch to
        // the Rich Presence branch, carrying the entry's application id as
        // the RPC client id plus its artwork URL and display name.
        let game = GameRef {
            app_id: "123456789012345678".to_string(),
            name: "RPC Game".to_string(),
            exe: "custom.exe".to_string(),
        };
        let cache = catalog_cache(vec![
            catalog_app(
                "999999999999999999",
                "Exe Game",
                vec![exe_entry("a.exe")],
            ),
            catalog_app("123456789012345678", "RPC Game", Vec::new()),
        ]);

        match plan_rpc_launch(&cache, &game) {
            RpcPlan::Publish {
                client_id,
                artwork_url,
                display_name,
            } => {
                assert_eq!(client_id, "123456789012345678");
                assert_eq!(display_name, "RPC Game");
                assert_eq!(
                    artwork_url.as_deref(),
                    Some("https://cdn.example/icon.png")
                );
            }
            other => panic!("expected RpcPlan::Publish, got {other:?}"),
        }
    }

    #[test]
    fn rpc_plan_falls_through_for_exe_games_and_unknown_apps() {
        // **Validates: Requirement 6.1**
        // Games whose catalog entry still lists Windows executables keep the
        // fake-exe launch path, and app ids absent from the catalog do too,
        // matching the Electron `catalogGame?.executables.length === 0` gate.
        let exe_game = GameRef {
            app_id: "123456789012345678".to_string(),
            name: "Exe Game".to_string(),
            exe: "a.exe".to_string(),
        };
        let cache = catalog_cache(vec![
            catalog_app(
                "123456789012345678",
                "Exe Game",
                vec![exe_entry("a.exe")],
            ),
            catalog_app("888888888888888888", "Lonely", Vec::new()),
        ]);

        assert!(matches!(
            plan_rpc_launch(&cache, &exe_game),
            RpcPlan::NotRpc
        ));

        let unknown = GameRef {
            app_id: "777777777777777777".to_string(),
            name: "Ghost".to_string(),
            exe: "g.exe".to_string(),
        };
        assert!(matches!(
            plan_rpc_launch(&cache, &unknown),
            RpcPlan::NotRpc
        ));
    }

    #[test]
    fn rpc_plan_flags_malformed_client_ids_and_derives_display_names() {
        // **Validates: Requirement 6.1**
        // A zero-executable entry whose id is not a Discord snowflake must
        // report the invalid-id presence error instead of publishing; the
        // display name falls back from the saved name to the exe file name.
        let cache = catalog_cache(vec![catalog_app("12345", "Short Id", Vec::new())]);

        let named = GameRef {
            app_id: "12345".to_string(),
            name: "Named".to_string(),
            exe: "x.exe".to_string(),
        };
        match plan_rpc_launch(&cache, &named) {
            RpcPlan::InvalidClientId { display_name } => assert_eq!(display_name, "Named"),
            other => panic!("expected RpcPlan::InvalidClientId, got {other:?}"),
        }

        let nameless = GameRef {
            app_id: "12345".to_string(),
            name: String::new(),
            exe: "bin/Title.exe".to_string(),
        };
        match plan_rpc_launch(&cache, &nameless) {
            RpcPlan::InvalidClientId { display_name } => {
                assert_eq!(display_name, "Title.exe")
            }
            other => panic!("expected RpcPlan::InvalidClientId, got {other:?}"),
        }
    }

    #[test]
    fn discord_app_id_validation_matches_the_snowflake_shape() {
        // The Electron RPC branch gates on /^\d{17,20}$/.
        assert!(is_discord_app_id("12345678901234567"));
        assert!(is_discord_app_id(&"1".repeat(20)));
        assert!(!is_discord_app_id(&"1".repeat(16)));
        assert!(!is_discord_app_id(&"1".repeat(21)));
        assert!(!is_discord_app_id("12345678901234567a"));
        assert!(!is_discord_app_id(""));
        assert!(!is_discord_app_id("123456789012345 6"));
    }

    #[test]
    fn presence_payload_carries_name_and_message() {
        // **Validates: Requirement 6.4**
        // Presence outcomes reach the frontend as `{ name, message }`.
        let payload = presence_payload("Halo 2", "Discord accepted the Rich Presence update.");
        assert_eq!(payload["name"], "Halo 2");
        assert_eq!(
            payload["message"],
            "Discord accepted the Rich Presence update."
        );
        let payload = presence_payload("Halo 2", "Discord desktop IPC is unavailable.");
        assert_eq!(payload["message"], "Discord desktop IPC is unavailable.");
    }

    #[tokio::test]
    async fn stop_cancels_the_rpc_token_of_a_presence_only_game() {
        // **Validates: Requirement 6.6**
        // A gameKey with no child process but a live Rich Presence token
        // counts as running, and stopping it cancels the token and drops the
        // registration.
        let running = running_map();
        let rpc_cancels = rpc_map();
        let token = CancellationToken::new();
        rpc_cancels
            .lock()
            .unwrap()
            .insert("9::rpc.exe".to_string(), token.clone());

        let result =
            stop_game(Some("9::rpc.exe".to_string()), &running, &rpc_cancels)
                .await
                .unwrap();

        assert!(result.ok);
        assert!(result.stopped);
        assert_eq!(result.game_key.as_deref(), Some("9::rpc.exe"));
        assert!(rpc_cancels.lock().unwrap().is_empty());
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn stop_all_cancels_rpc_tokens_alongside_children() {
        // **Validates: Requirement 6.6**
        // Stop-all sweeps the union of process keys and Rich Presence keys —
        // including a gameKey tracked by both maps — killing every child and
        // cancelling every token exactly once.
        let running = running_map();
        let rpc_cancels = rpc_map();
        running
            .lock()
            .unwrap()
            .insert("7::a.exe".to_string(), sleeper_command().spawn().unwrap());

        let both_token = CancellationToken::new();
        rpc_cancels
            .lock()
            .unwrap()
            .insert("7::a.exe".to_string(), both_token.clone());
        let rpc_token = CancellationToken::new();
        rpc_cancels
            .lock()
            .unwrap()
            .insert("9::rpc.exe".to_string(), rpc_token.clone());

        let result = stop_game(None, &running, &rpc_cancels).await.unwrap();

        assert!(result.ok);
        assert!(result.stopped);
        assert!(result.game_key.is_none());
        assert!(running.lock().unwrap().is_empty());
        assert!(rpc_cancels.lock().unwrap().is_empty());
        assert!(rpc_token.is_cancelled());
        assert!(both_token.is_cancelled());
    }
}
