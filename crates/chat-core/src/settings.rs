//! User-facing app settings. Everything a user can change lives here, never in
//! an environment variable or a hand-edited config file. Only booleans are
//! stored: account credentials stay in the providers' encrypted session files
//! (`provider-telegram`, `provider-sidecar`), never in this file.

use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize};

/// Which appearance the app draws (T-37). Persisted with the other settings;
/// `System` follows the OS theme, which Rune keeps live.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

/// T-49/T-50: which backend runs WhatsApp. Native `whatsapp-rust` is the default
/// as of T-50; the Go sidecar remains temporarily selectable via stored settings
/// or `CHATMUX_WHATSAPP_BACKEND=sidecar`. Stored names are parsed leniently
/// (unknown -> Native), exactly like the theme.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WhatsAppBackend {
    Sidecar,
    #[default]
    Native,
}

/// Maps a stored backend name to a backend; unknown names default to Native
/// instead of failing the parse. Mirrors `wa_backend_from_raw` in
/// `spec/LAWS.bend`.
///
/// LAW: whatsapp_backend_stored_sidecar
/// LAW: whatsapp_backend_default_native
pub fn backend_from_preference(raw: &str) -> WhatsAppBackend {
    match raw.trim() {
        "sidecar" => WhatsAppBackend::Sidecar,
        _ => WhatsAppBackend::Native,
    }
}

/// The env `whatsapp_backend` beats the stored setting; an unknown env value
/// falls back to Native, so a typo can never switch away from the default
/// silently. Mirrors `wa_backend_selection` in `spec/LAWS.bend`.
///
/// LAW: whatsapp_backend_env_native
/// LAW: whatsapp_backend_env_sidecar
/// LAW: whatsapp_backend_env_unknown_native
/// LAW: whatsapp_backend_stored_follows
pub fn whatsapp_backend_selection(env: Option<&str>, stored: WhatsAppBackend) -> WhatsAppBackend {
    match env.map(str::trim) {
        Some("native") => WhatsAppBackend::Native,
        Some("sidecar") => WhatsAppBackend::Sidecar,
        Some(_) => WhatsAppBackend::Native,
        None => stored,
    }
}

/// The stored value a Settings backend switch writes: the picked backend,
/// whether or not a `CHATMUX_WHATSAPP_BACKEND` override is set, so clearing
/// the override restores the user's choice. The switch never resolves the
/// effective backend itself: startup keeps resolving it through
/// [`whatsapp_backend_selection`] (env beats stored), so a switch takes
/// effect after a restart. Mirrors `settings_backend_switch` in
/// `spec/LAWS.bend`.
///
/// LAW: settings_backend_switch_writes_stored
/// LAW: settings_backend_switch_follows_at_restart
/// LAW: settings_backend_switch_env_beats
pub fn settings_backend_switch(
    env: Option<&str>,
    stored: WhatsAppBackend,
    picked: WhatsAppBackend,
) -> WhatsAppBackend {
    // The rule is that the write consults neither: the override only wins at
    // startup, through whatsapp_backend_selection.
    let _ = (env, stored);
    picked
}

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
    /// The user has passed the first-run Welcome screen (signed in or skipped).
    pub welcome_done: bool,
    /// The release-only demo-row cleanup already ran. Set after a successful
    /// purge so later starts skip it (T-26).
    pub demo_purged: bool,
    /// The appearance the user chose (T-37); `System` follows the OS. An
    /// unknown stored name defaults to System instead of failing the whole
    /// parse, so the other settings survive.
    #[serde(default, deserialize_with = "stored_theme")]
    pub theme: ThemePreference,
    /// T-46: index of the chosen accent colour swatch (`0..6`), synced with `tok::accent`.
    #[serde(default)]
    pub accent: u8,
    /// T-46: explicit reduce-motion toggle (ORed with the OS reduced-motion setting).
    #[serde(default)]
    pub reduce_motion: bool,
    /// T-46: UI text zoom percentage (`90..=150`, default `100`).
    #[serde(default = "default_text_zoom")]
    pub text_zoom: u16,
    /// T-49/T-50: the WhatsApp backend. An unknown stored name defaults to
    /// Native; the env `CHATMUX_WHATSAPP_BACKEND` overrides at selection.
    #[serde(default, deserialize_with = "stored_backend")]
    pub whatsapp_backend: WhatsAppBackend,
}

fn default_text_zoom() -> u16 {
    100
}

/// Deserialises the stored backend leniently: [`backend_from_preference`]
/// maps anything unknown to Native, so only malformed JSON quarantines the
/// file.
fn stored_backend<'de, D>(deserializer: D) -> Result<WhatsAppBackend, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    Ok(backend_from_preference(&raw))
}

/// Deserialises the stored theme leniently: [`theme_from_preference`] maps
/// anything unknown to System, so only malformed JSON quarantines the file.
fn stored_theme<'de, D>(deserializer: D) -> Result<ThemePreference, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    Ok(theme_from_preference(&raw))
}

/// Maps a stored theme name to a preference; unknown names default to
/// System. Mirrors `theme_from_raw` in `spec/LAWS.bend`.
///
/// LAW: settings_theme_known_light
/// LAW: settings_theme_known_dark
/// LAW: settings_unknown_theme_defaults
pub fn theme_from_preference(raw: &str) -> ThemePreference {
    match raw {
        "Light" => ThemePreference::Light,
        "Dark" => ThemePreference::Dark,
        _ => ThemePreference::System,
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            notifications: true,
            previews: true,
            start_minimized: false,
            welcome_done: false,
            demo_purged: false,
            theme: ThemePreference::System,
            accent: 0,
            reduce_motion: false,
            text_zoom: default_text_zoom(),
            whatsapp_backend: WhatsAppBackend::Native,
        }
    }
}

/// What to do with the settings file before parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsLoad {
    /// No file yet: defaults, no warning.
    Defaults,
    /// Parsed cleanly: use it.
    Use,
    /// Present but corrupt: move it aside, then default.
    Quarantine,
}

/// Corrupt settings are quarantined, never silently overwritten. Mirrors
/// `settings_load_action` in `spec/LAWS.bend`.
///
/// LAW: settings_corrupt_quarantined
/// LAW: settings_missing_defaults
/// LAW: settings_valid_used
pub fn settings_load_action(read_ok: bool, parsed: bool) -> SettingsLoad {
    match (read_ok, parsed) {
        (true, true) => SettingsLoad::Use,
        (true, false) => SettingsLoad::Quarantine,
        (false, _) => SettingsLoad::Defaults,
    }
}

impl Settings {
    /// Loads `settings.json`; a missing file is the defaults, so a first run
    /// never needs a config file. A corrupt file is moved to
    /// `settings.json.bad` before the defaults are used, so a later save never
    /// silently overwrites it.
    pub fn load(path: &Path) -> Self {
        let raw = std::fs::read_to_string(path).ok();
        let parsed = raw
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok());
        match settings_load_action(raw.is_some(), parsed.is_some()) {
            SettingsLoad::Use => parsed.unwrap_or_default(),
            SettingsLoad::Defaults => Self::default(),
            SettingsLoad::Quarantine => {
                let bad = path.with_extension("json.bad");
                eprintln!(
                    "chatmux: settings file {} is corrupt; moving it to {}",
                    path.display(),
                    bad.display()
                );
                if let Err(rename) = std::fs::rename(path, &bad) {
                    eprintln!(
                        "chatmux: cannot move corrupt settings to {}: {rename}",
                        bad.display()
                    );
                }
                Self::default()
            }
        }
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

/// Whether the release-only demo-row cleanup should run now. Yes on the first
/// release start; never after the flag records success, and never in a debug
/// build (which is what the demo dataset exists for). Mirrors
/// `seed_purge_needed` in `spec/LAWS.bend`.
///
/// LAW: seed_purge_runs_first_release
/// LAW: seed_purge_skipped_when_done
/// LAW: seed_purge_skipped_in_debug
pub fn seed_purge_needed(demo_purged: bool, debug_build: bool) -> bool {
    match demo_purged {
        true => false,
        false => !debug_build,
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
