//! Desktop shortcut command: create a `.lnk` on the user's desktop pointing
//! at a game's fake executable.
//!
//! Port of the Electron IPC handler `launcher/createShortcut` in
//! `electron/src/main.js`. Windows writes a real shortcut (target, working
//! directory, display-name argument, numeric-suffix collision avoidance);
//! Linux reports that shortcuts are unsupported. Failures are returned as
//! `ShortcutResult { ok: false, error }` payloads — exactly the shape the
//! Electron handler answered with — so the renderer can surface the message
//! instead of handling a rejected invoke.
//!
//! Requirements 7.1–7.5.

use serde::Serialize;
use std::path::{Path, PathBuf};
use tauri::AppHandle;

#[cfg(target_os = "windows")]
use crate::launcher::GameRef;
#[cfg(target_os = "windows")]
use tauri::Manager;

/// Result of a shortcut request, mirroring the Electron
/// `launcher/createShortcut` payload (`ok` plus either `path` or `error`).
#[derive(Debug, Clone, Serialize)]
pub struct ShortcutResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ShortcutResult {
    fn failure(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            path: None,
            error: Some(message.into()),
        }
    }
}

/// Create a desktop shortcut for one saved library entry.
///
/// **Validates: Requirements 7.1, 7.2, 7.3, 7.4, 7.5** via
/// [`create_shortcut_impl`].
#[tauri::command]
pub async fn create_shortcut(
    app_id: String,
    exe: String,
    app_handle: AppHandle,
) -> Result<ShortcutResult, String> {
    Ok(create_shortcut_impl(app_id, exe, app_handle).await)
}

/// Windows implementation: materialise the fake exe (the shortcut target must
/// exist on disk — the same precondition the Electron handler enforced by
/// calling `ensureFakeExeForGame`), resolve the desktop folder, pick a free
/// `Game.lnk` / `Game (2).lnk` name, and write the link with the game's
/// folder as working directory and its display name as the launch argument.
#[cfg(target_os = "windows")]
async fn create_shortcut_impl(
    app_id: String,
    exe: String,
    app_handle: AppHandle,
) -> ShortcutResult {
    // The library load touches the filesystem synchronously; keep it off the
    // async runtime like the other commands do.
    let load_handle = app_handle.clone();
    let my_games = match tokio::task::spawn_blocking(move || {
        crate::library::load_my_games(&load_handle)
    })
    .await
    {
        Ok(Ok(games)) => games,
        Ok(Err(e)) => return ShortcutResult::failure(e.to_string()),
        Err(e) => return ShortcutResult::failure(e.to_string()),
    };

    let game = match my_games
        .iter()
        .find(|game| crate::library::matches_exact(game, &app_id, &exe))
    {
        Some(game) => game.clone(),
        None => return ShortcutResult::failure("Game not found in library."),
    };

    let game_ref = GameRef {
        app_id: game.app_id.clone(),
        name: game.name.clone(),
        exe: game.exe.clone(),
    };

    // Shortcut target + working directory, exactly like the Electron
    // handler's `ensureFakeExeForGame` call: also copies the sidecar in place
    // when the game was never launched before.
    let dest_exe = match crate::launcher::ensure_fake_exe(&game_ref, &app_handle).await {
        Ok(path) => path,
        Err(e) => return ShortcutResult::failure(e.to_string()),
    };

    let desktop_dir = match app_handle.path().desktop_dir() {
        Ok(dir) => dir,
        Err(e) => {
            return ShortcutResult::failure(format!("Could not resolve the desktop folder: {e}"))
        }
    };

    let base_name = shortcut_base_name(&game.name, &dest_exe);
    let shortcut_path = pick_shortcut_path(&desktop_dir, &base_name);

    let arguments = shortcut_arguments(&display_name(&game.name, &dest_exe));

    let mut sl = match mslnk::ShellLink::new(&dest_exe) {
        Ok(sl) => sl,
        Err(e) => return ShortcutResult::failure(format!("Failed to create shortcut: {e}")),
    };
    // `ShellLink::new` already records the target's parent as the working
    // directory; restate it explicitly so Requirement 7.1 holds even if the
    // constructor's defaults change.
    if let Some(working_dir) = dest_exe.parent() {
        sl.set_working_dir(Some(working_dir.to_string_lossy().into_owned()));
    }
    sl.set_arguments(Some(arguments));

    if let Err(e) = sl.create_lnk(&shortcut_path) {
        return ShortcutResult::failure(format!("Failed to create shortcut: {e}"));
    }

    ShortcutResult {
        ok: true,
        path: Some(shortcut_path.to_string_lossy().into_owned()),
        error: None,
    }
}

/// Non-Windows implementation: shortcuts are a Windows-only feature, so the
/// request resolves to the Electron-era unsupported message instead of an
/// error/rejection. Requirement 7.5.
#[cfg(not(target_os = "windows"))]
async fn create_shortcut_impl(
    _app_id: String,
    _exe: String,
    _app_handle: AppHandle,
) -> ShortcutResult {
    ShortcutResult::failure("Shortcuts are only supported on Windows.")
}

// ---------------------------------------------------------------------------
// Pure helpers (mirrors of the Electron handler's local logic)
// ---------------------------------------------------------------------------

/// Port of `sanitizeFolderName` in `electron/src/main.js`: replace every
/// character Windows forbids in a name (plus control characters) with `_`,
/// trim whitespace, cap at 128 characters.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn sanitize_folder_name(name: &str) -> String {
    let sanitized: String = name
        .chars()
        .map(|c| {
            if "<>:\"/\\|?*".contains(c) || (c as u32) < 0x20 {
                '_'
            } else {
                c
            }
        })
        .collect();
    sanitized.trim().chars().take(128).collect()
}

/// The shortcut's file base name: the game's display name when present, else
/// the target executable's file stem (`path.basename(destExePath, ext)` in
/// the Electron handler), sanitised for the filesystem, falling back to
/// `"Game"` — mirroring
/// `sanitizeFolderName(game.name || stem) || 'Game'`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn shortcut_base_name(game_name: &str, dest_exe: &Path) -> String {
    let raw = if !game_name.trim().is_empty() {
        game_name.to_string()
    } else {
        dest_exe
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let sanitized = sanitize_folder_name(if raw.is_empty() {
        "UnknownApp"
    } else {
        &raw
    });
    if sanitized.is_empty() {
        "Game".to_string()
    } else {
        sanitized
    }
}

/// The fake window's title argument carried by the shortcut:
/// `String(game.name || path.basename(destExePath))` wrapped in quotes with
/// embedded quotes escaped, exactly like the Electron handler's `args` value.
/// Requirement 7.2.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn shortcut_arguments(display_name: &str) -> String {
    format!("\"{}\"", display_name.replace('"', "\\\""))
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn display_name(game_name: &str, dest_exe: &Path) -> String {
    if !game_name.trim().is_empty() {
        return game_name.to_string();
    }
    dest_exe
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Game".to_string())
}

/// Resolve the destination `.lnk` path on the desktop: `<base>.lnk` when
/// free, otherwise the first free `<base> (n).lnk` for `n` in 2..1000 — the
/// Electron handler's collision loop. When every candidate is taken the
/// original path is returned (last-resort overwrite, same as Electron).
/// Requirement 7.3.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn pick_shortcut_path(desktop_dir: &Path, base_name: &str) -> PathBuf {
    let shortcut_path = desktop_dir.join(format!("{base_name}.lnk"));
    if !shortcut_path.exists() {
        return shortcut_path;
    }
    for i in 2u32..1000 {
        let candidate = desktop_dir.join(format!("{base_name} ({i}).lnk"));
        if !candidate.exists() {
            return candidate;
        }
    }
    shortcut_path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitisation_replaces_forbidden_characters() {
        // **Validates: Requirement 7.3**
        // Port of `sanitizeFolderName`: forbidden characters and control
        // characters become `_`, whitespace is trimmed, length is capped.
        assert_eq!(sanitize_folder_name("A/B\\C:D"), "A_B_C_D");
        assert_eq!(sanitize_folder_name("a<b>c\"d|e?f*g"), "a_b_c_d_e_f_g");
        assert_eq!(sanitize_folder_name("con\0trol"), "con_trol");
        assert_eq!(sanitize_folder_name("  padded  "), "padded");
        assert_eq!(sanitize_folder_name(&"x".repeat(300)).len(), 128);
    }

    #[test]
    fn base_name_prefers_display_name_then_exe_stem() {
        // **Validates: Requirements 7.1, 7.3**
        let exe = Path::new(r"C:\userData\games\42\apex\R5apex.exe");
        assert_eq!(shortcut_base_name("Some Game", exe), "Some Game");
        assert_eq!(shortcut_base_name("", exe), "R5apex");
        assert_eq!(shortcut_base_name("   ", exe), "R5apex");
        // Sanitisation still applies to the game-supplied name.
        assert_eq!(shortcut_base_name("Bad: Name?", exe), "Bad_ Name_");
    }

    #[test]
    fn arguments_quote_the_display_name() {
        // **Validates: Requirement 7.2**
        assert_eq!(shortcut_arguments("Apex Legends"), "\"Apex Legends\"");
        // Embedded quotes are escaped before wrapping, like the handler.
        assert_eq!(shortcut_arguments("Sa\"y"), "\"Sa\\\"y\"");
    }

    #[test]
    fn shortcut_result_serialises_electron_payload_shape() {
        // **Validates: Requirement 7.4**
        let ok = ShortcutResult {
            ok: true,
            path: Some(r"C:\Users\me\Desktop\Game.lnk".to_string()),
            error: None,
        };
        let json = serde_json::to_string(&ok).unwrap();
        assert!(json.contains("\"ok\""));
        assert!(json.contains("\"path\""));
        assert!(!json.contains("\"error\""));

        let failed = ShortcutResult::failure("Failed to create shortcut.");
        let json = serde_json::to_string(&failed).unwrap();
        assert!(json.contains("\"error\""));
        assert!(!json.contains("\"path\""));
        assert!(!json.contains("\"ok\":true"));
    }

    #[test]
    fn collision_avoidance_appends_numeric_suffixes() {
        // **Validates: Requirement 7.3**
        // Property: the chosen path never overwrites an existing `.lnk` while
        // any free `<base> (n).lnk` candidate remains.
        let root = std::env::temp_dir().join(format!(
            "dfgl-shortcut-test-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::create_dir_all(&root).unwrap();

        // Nothing exists yet → bare name.
        let chosen = pick_shortcut_path(&root, "Game");
        assert_eq!(chosen, root.join("Game.lnk"));

        // Bare name taken → first free numeric suffix.
        std::fs::write(root.join("Game.lnk"), b"lnk").unwrap();
        std::fs::write(root.join("Game (2).lnk"), b"lnk").unwrap();
        let chosen = pick_shortcut_path(&root, "Game");
        assert_eq!(chosen, root.join("Game (3).lnk"));

        // Existing files are never the chosen destination.
        for base in ["Game", "Other"] {
            std::fs::write(root.join(format!("{base}.lnk")), b"lnk").unwrap();
            std::fs::write(root.join(format!("{base} (2).lnk")), b"lnk").unwrap();
            let chosen = pick_shortcut_path(&root, base);
            let name = chosen.file_name().unwrap().to_string_lossy().into_owned();
            assert!(
                name == format!("{base} (3).lnk"),
                "unexpected collision pick: {name}"
            );
            assert!(!chosen.exists());
        }

        std::fs::remove_dir_all(&root).ok();
    }
}
