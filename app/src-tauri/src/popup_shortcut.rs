//! The global shortcut that opens Clipboard History, configurable in Settings.
//!
//! It used to be fixed at ⌘⇧V / Ctrl+Shift+V. That is also the "paste
//! without formatting" shortcut of Chrome, Google Docs/Slides/Chat, Slack and
//! many other apps, and a global shortcut takes the keystroke before the app
//! sees it: every attempt to paste without formatting opened Clipet instead.
//! The default is now ⌃⌘V (macOS) / Ctrl+Alt+V (Windows), and any shortcut
//! can be chosen; plain-paste shortcuts are refused, and choosing one of the
//! paste-without-formatting shortcuts is allowed with a warning.

use crate::db;
use std::sync::Mutex;
use tauri::{AppHandle, Manager};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

const SETTING: &str = "popup_shortcut";

#[cfg(target_os = "macos")]
pub const DEFAULT: &str = "Ctrl+Cmd+V";
#[cfg(not(target_os = "macos"))]
pub const DEFAULT: &str = "Ctrl+Alt+V";

/// What is registered right now (also read by Screen Privacy, so its own
/// shortcuts never collide with it).
static CURRENT: Mutex<Option<Shortcut>> = Mutex::new(None);

/// The shortcut that opens Clipboard History.
pub fn current() -> Shortcut {
    CURRENT
        .lock()
        .ok()
        .and_then(|c| *c)
        .unwrap_or_else(|| DEFAULT.parse().expect("the default shortcut parses"))
}

fn same(a: &str, b: &str) -> bool {
    match (a.parse::<Shortcut>(), b.parse::<Shortcut>()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Why a shortcut can't be used, if it can't. Pure, for tests.
pub fn refusal(accelerator: &str) -> Option<String> {
    let Ok(shortcut) = accelerator.parse::<Shortcut>() else {
        return Some(format!("“{accelerator}” isn't a shortcut Clipet understands. Try something like {DEFAULT}."));
    };
    if shortcut.mods.is_empty() {
        return Some("Use at least one modifier key (⌘, Ctrl, Alt or Shift) so typing isn't affected.".to_string());
    }
    for paste in ["Cmd+V", "Ctrl+V", "Shift+Insert"] {
        if same(accelerator, paste) {
            return Some(format!("{accelerator} is the normal paste shortcut; Clipet would take it from every app."));
        }
    }
    None
}

/// A note shown with a shortcut that apps use for "paste without
/// formatting" (it still works, but those apps lose that shortcut).
pub fn warning(accelerator: &str) -> Option<String> {
    let match_style = ["Cmd+Shift+V", "Ctrl+Shift+V", "Alt+Shift+Cmd+V"];
    match_style.iter().any(|s| same(accelerator, s)).then(|| {
        format!("{accelerator} is “Paste without formatting” in Chrome, Google Docs, Slides and Chat, Slack and other apps. With Clipet using it, those apps never receive it.")
    })
}

fn stored(app: &AppHandle) -> String {
    app.path()
        .app_data_dir()
        .ok()
        .and_then(|dir| db::get_setting(&db::open(&dir), SETTING))
        .filter(|s| refusal(s).is_none())
        .unwrap_or_else(|| DEFAULT.to_string())
}

/// Registers `accelerator` in place of the current shortcut. On failure the
/// previous shortcut stays registered.
fn apply(app: &AppHandle, accelerator: &str) -> Result<(), String> {
    let shortcut: Shortcut = accelerator.parse().map_err(|_| format!("“{accelerator}” isn't a valid shortcut."))?;
    let global = app.global_shortcut();
    let previous = *CURRENT.lock().map_err(|_| "shortcut state is unavailable".to_string())?;
    if previous == Some(shortcut) {
        return Ok(());
    }
    let handle = app.clone();
    global
        .on_shortcut(shortcut, move |_app, _shortcut, event| {
            if event.state() == ShortcutState::Pressed {
                crate::toggle_history_window(&handle);
            }
        })
        .map_err(|e| format!("{accelerator} couldn't be registered (another app or Clipet feature may be using it): {e}"))?;
    if let Some(previous) = previous {
        let _ = global.unregister(previous);
    }
    *CURRENT.lock().map_err(|_| "shortcut state is unavailable".to_string())? = Some(shortcut);
    if let Some(item) = app.try_state::<TrayItem>() {
        let _ = item.0.set_accelerator(Some(accelerator));
    }
    Ok(())
}

/// The tray's "Open Clipboard History" item, which shows the shortcut.
pub struct TrayItem(pub tauri::menu::MenuItem<tauri::Wry>);

/// Called once at startup.
pub fn register_at_launch(app: &AppHandle) -> Result<(), String> {
    let accelerator = stored(app);
    apply(app, &accelerator).or_else(|e| {
        // A stored shortcut another app has taken since: fall back to the default.
        if accelerator == DEFAULT { Err(e) } else { apply(app, DEFAULT) }
    })
}

pub fn label_for_menu(app: &AppHandle) -> String {
    stored(app)
}

#[derive(serde::Serialize)]
pub struct Status {
    shortcut: String,
    default: String,
    warning: Option<String>,
}

#[tauri::command]
pub fn popup_shortcut_get(app: AppHandle) -> Status {
    let shortcut = stored(&app);
    Status { warning: warning(&shortcut), default: DEFAULT.to_string(), shortcut }
}

#[tauri::command]
pub fn popup_shortcut_set(app: AppHandle, shortcut: String) -> Result<Status, String> {
    let shortcut = shortcut.trim().to_string();
    if let Some(reason) = refusal(&shortcut) {
        return Err(reason);
    }
    apply(&app, &shortcut)?;
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    db::set_setting(&db::open(&dir), SETTING, &shortcut);
    Ok(popup_shortcut_get(app))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_not_a_paste_without_formatting_shortcut() {
        assert!(refusal(DEFAULT).is_none());
        assert!(warning(DEFAULT).is_none());
        assert_ne!(DEFAULT.parse::<Shortcut>().unwrap(), "Cmd+Shift+V".parse::<Shortcut>().unwrap());
        assert_ne!(DEFAULT.parse::<Shortcut>().unwrap(), "Ctrl+Shift+V".parse::<Shortcut>().unwrap());
    }

    #[test]
    fn the_old_shortcut_is_allowed_with_a_warning() {
        assert!(refusal("Cmd+Shift+V").is_none());
        assert!(warning("Cmd+Shift+V").unwrap().contains("Paste without formatting"));
        assert!(warning("ctrl+shift+v").is_some(), "case and order don't matter");
        assert!(warning("Shift+Ctrl+V").is_some());
    }

    #[test]
    fn plain_paste_and_unmodified_keys_are_refused() {
        assert!(refusal("Cmd+V").is_some());
        assert!(refusal("Ctrl+V").is_some());
        assert!(refusal("V").is_some());
        assert!(refusal("Ctrl+Banana").is_some());
        assert!(refusal("Ctrl+Alt+Space").is_none());
    }
}
