//! User-facing app settings. Everything a user can change lives here, never in
//! an environment variable or a hand-edited config file. Only booleans are
//! stored: account credentials stay in the providers' encrypted session files
//! (`provider-telegram`, `provider-sidecar`), never in this file.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// A tiny TOML-compatible JSON document written atomically to the app data dir.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Desktop notifications on/off.
    pub notifications: bool,
    /// Show the message body in a toast (sender-only when off).
    pub previews: bool,
    /// Launch hidden in the tray.
    pub start_minimized: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            notifications: true,
            previews: true,
            start_minimized: false,
        }
    }
}

impl Settings {
    /// Loads `settings.json`; a missing or unreadable file is the defaults, so a
    /// first run never needs a config file.
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    /// Writes `settings.json` through a temp file and rename, so a crash never
    /// leaves a half-written file.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let Some(parent) = path.parent() else {
            return Err(String::from("settings path has no parent"));
        };
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        let body =
            serde_json::to_vec_pretty(self).map_err(|error| format!("settings encode: {error}"))?;
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, body)
            .map_err(|error| format!("cannot write {}: {error}", temp.display()))?;
        std::fs::rename(&temp, path)
            .map_err(|error| format!("cannot replace {}: {error}", path.display()))
    }
}

/// Notifications off silences every toast, whatever the per-message gate said.
///
/// LAW: settings_notifications_off_no_toast
/// LAW: settings_notifications_on_keeps
pub fn notifications_allowed(enabled: bool, decided: bool) -> bool {
    enabled && decided
}

/// Previews off keeps the sender but drops the body from a toast. Mirrors
/// `preview_body_len`: the length is zero exactly when previews are off.
///
/// LAW: settings_previews_off_no_body
/// LAW: settings_previews_on_keeps_body
pub fn toast_body(previews: bool, body: &str) -> &str {
    if previews { body } else { "" }
}
