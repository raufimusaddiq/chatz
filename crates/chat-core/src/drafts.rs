//! T-29: per-room composer drafts. One draft per `(platform, room)` pair,
//! kept while the app runs (switching rooms never loses or mixes them) and
//! persisted to `drafts.json` in the app data dir on quit, outside
//! `settings.json`. A corrupt file falls back to empty drafts.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::model::{Platform, RoomId};

/// The on-disk shape: `"platform\u{1}room id"` -> draft text.
#[derive(Debug, Default, Serialize, Deserialize)]
struct DraftFile {
    #[serde(default)]
    entries: Vec<(String, String)>,
}

fn draft_key(platform: Platform, room: &RoomId) -> String {
    format!("{}\u{1}{}", platform.as_str(), room.as_str())
}

fn parse_key(key: &str) -> Option<(Platform, RoomId)> {
    let (platform, room) = key.split_once('\u{1}')?;
    Some((Platform::parse(platform)?, RoomId::new(room)))
}

/// The per-room draft book. Empty drafts are removed, so the file holds only
/// rooms that actually have text.
#[derive(Debug, Default)]
pub struct Drafts(BTreeMap<(Platform, RoomId), String>);

impl Drafts {
    /// T-29: the draft one room holds, exactly what its composer showed when
    /// the room was last active. Mirrors `draft_here` after `draft_write` in
    /// `spec/LAWS.bend`.
    ///
    /// LAW: draft_survives_switch
    pub fn get(&self, platform: Platform, room: &RoomId) -> Option<&str> {
        self.0
            .get(&(platform, room.clone()))
            .map(String::as_str)
            .filter(|text| !text.is_empty())
    }

    /// T-29: write one room's draft. The BTreeMap entry write touches only
    /// that key, so every other room's draft is untouched (isolation); an
    /// empty text removes the entry. Mirrors `draft_write` in
    /// `spec/LAWS.bend`.
    ///
    /// LAW: draft_isolation_other_room
    pub fn set(&mut self, platform: Platform, room: &RoomId, text: &str) {
        let key = (platform, room.clone());
        if text.is_empty() {
            self.0.remove(&key);
        } else {
            self.0.insert(key, text.to_owned());
        }
    }

    /// Loads `drafts.json`; a missing or corrupt file is empty drafts, never
    /// an error (a draft is worth less than a blocked start).
    pub fn load(path: &Path) -> Self {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let Ok(file) = serde_json::from_str::<DraftFile>(&raw) else {
            eprintln!("chatmux: drafts file {} is corrupt; starting empty", path.display());
            return Self::default();
        };
        let mut drafts = Self::default();
        for (key, text) in file.entries {
            if let Some((platform, room)) = parse_key(&key) && !text.is_empty() {
                drafts.0.insert((platform, room), text);
            }
        }
        drafts
    }

    /// Writes `drafts.json` through a temp file and rename, like Settings, so
    /// a crash never leaves a half-written draft book.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let Some(parent) = path.parent() else {
            return Err(String::from("drafts path has no parent"));
        };
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        let file = DraftFile {
            entries: self
                .0
                .iter()
                .map(|((platform, room), text)| (draft_key(*platform, room), text.clone()))
                .collect(),
        };
        let body = serde_json::to_vec_pretty(&file)
            .map_err(|error| format!("drafts encode: {error}"))?;
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, body)
            .map_err(|error| format!("cannot write {}: {error}", temp.display()))?;
        std::fs::rename(&temp, path)
            .map_err(|error| format!("cannot replace {}: {error}", path.display()))
    }
}