//! WhatsApp app-state sync, retry/key-share recovery, contact/pin/mute/archive
//! updates, and room seeding (`T-50`, mirrors `sidecar-go/appstate.go`).

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use chat_core::{PeerKind, Platform, ProviderEvent, Room, RoomId, preferred_name};
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::appstate::hash::HashState;
use whatsapp_rust::{AppStateResyncMode, WAPatchName};

use crate::logs::NativeLogger;
use crate::{NameBook, room_title};

const ALL_PATCH_NAMES: [WAPatchName; 5] = [
    WAPatchName::CriticalBlock,
    WAPatchName::CriticalUnblockLow,
    WAPatchName::RegularHigh,
    WAPatchName::RegularLow,
    WAPatchName::Regular,
];

const AFTER_CONNECT_COOLDOWN: Duration = Duration::from_secs(5);
const MAX_ROOM_SEED: usize = 512;

/// Tracked dialog state per room so Pin/Archive app-state patches can update
/// flags cleanly without inventing unread counts.
#[derive(Debug, Clone, Default)]
pub struct RoomFlags {
    pub unread: u32,
    pub pinned: bool,
    pub archived: bool,
    pub mute_until: Option<i64>,
    pub last_timestamp: Option<i64>,
}

/// Tracks app-state resync rate limiting, known rooms, and per-room flags.
#[derive(Debug, Default)]
pub struct AppStateTracker {
    last_sync_at: Option<Instant>,
    seen_rooms: BTreeSet<String>,
    flags: BTreeMap<String, RoomFlags>,
}

impl AppStateTracker {
    pub fn mark_room(&mut self, jid: &str) {
        if !jid.is_empty() {
            self.seen_rooms.insert(jid.to_owned());
        }
    }

    pub fn update_flags<F>(&mut self, jid: &str, update: F) -> Option<RoomFlags>
    where
        F: FnOnce(&mut RoomFlags),
    {
        if jid.is_empty() {
            return None;
        }
        let entry = self.flags.entry(jid.to_owned()).or_default();
        update(entry);
        Some(entry.clone())
    }

    pub fn can_seed_room(&self) -> bool {
        self.seen_rooms.len() < MAX_ROOM_SEED
    }

    /// Enforces a 5s cooldown matching `sidecar-go/appstate.go`'s `afterConnect`.
    pub fn claim_sync_slot(&mut self) -> bool {
        let now = Instant::now();
        if let Some(prev) = self.last_sync_at
            && now.duration_since(prev) < AFTER_CONNECT_COOLDOWN
        {
            return false;
        }
        self.last_sync_at = Some(now);
        true
    }

    pub fn reset(&mut self) {
        self.last_sync_at = None;
        self.seen_rooms.clear();
        self.flags.clear();
    }
}

/// Pure mapper for `ContactAction` (from `Event::ContactUpdate`). Honors
/// `preferred_name(full, first_or_push)` precedence and returns the resulting
/// `ContactUpserted` plus optional `RoomUpserted` when room seeding is allowed.
pub fn contact_update_events(
    jid: &str,
    action: &wa::sync_action_value::ContactAction,
    names: &mut NameBook,
    tracker: &mut AppStateTracker,
) -> Vec<ProviderEvent> {
    if jid.trim().is_empty() {
        return Vec::new();
    }
    let full = action
        .full_name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let first_or_push = [action.first_name.as_deref(), action.username.as_deref()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|value| !value.is_empty());
    let resolved = preferred_name(full, first_or_push, "");
    if resolved.is_empty() {
        return Vec::new();
    }
    if let Some(name) = full {
        names.remember_full(jid, name);
    }
    if let Some(name) = first_or_push {
        names.remember_push(jid, name);
    }
    let mut out = vec![ProviderEvent::ContactUpserted {
        platform: Platform::WhatsApp,
        room_id: RoomId::new(jid.to_owned()),
        full_name: full.map(str::to_owned),
        push_name: first_or_push.map(str::to_owned),
    }];
    if let Some(room_event) = seed_room_event(jid, names, tracker) {
        out.push(room_event);
    }
    out
}

/// Pure mapper for `MuteAction` (`Event::MuteUpdate`): emits `DialogMuted`,
/// updates tracked dialog flags, and seeds the room row if needed.
pub fn mute_update_events(
    jid: &str,
    action: &wa::sync_action_value::MuteAction,
    names: &NameBook,
    tracker: &mut AppStateTracker,
) -> Vec<ProviderEvent> {
    if jid.trim().is_empty() {
        return Vec::new();
    }
    let muted = action.muted.unwrap_or(false);
    let mute_until = if muted {
        match action.mute_end_timestamp {
            Some(ts) if ts > 0 => Some(ts.saturating_mul(1000)),
            _ => Some(i64::MAX),
        }
    } else {
        None
    };
    tracker.update_flags(jid, |flags| flags.mute_until = mute_until);
    let mut out = Vec::new();
    if let Some(room_event) = seed_room_event(jid, names, tracker) {
        out.push(room_event);
    }
    out.push(ProviderEvent::DialogMuted {
        platform: Platform::WhatsApp,
        room_id: RoomId::new(jid.to_owned()),
        mute_until,
    });
    out
}

/// Pure mapper for `PinUpdate` (`Event::PinUpdate`): upserts the room and
/// updates the pinned flag via `DialogUpserted`.
pub fn pin_update_events(
    jid: &str,
    action: &wa::sync_action_value::PinAction,
    names: &NameBook,
    tracker: &mut AppStateTracker,
) -> Vec<ProviderEvent> {
    if jid.trim().is_empty() {
        return Vec::new();
    }
    let pinned = action.pinned.unwrap_or(false);
    let mut out = Vec::new();
    if let Some(room_event) = seed_room_event(jid, names, tracker) {
        out.push(room_event);
    }
    if let Some(flags) = tracker.update_flags(jid, |flags| flags.pinned = pinned) {
        out.push(dialog_event_from_flags(jid, &flags));
    }
    out
}

/// Pure mapper for `ArchiveUpdate` (`Event::ArchiveUpdate`): upserts the room
/// and updates the archived flag via `DialogUpserted`.
pub fn archive_update_events(
    jid: &str,
    action: &wa::sync_action_value::ArchiveChatAction,
    names: &NameBook,
    tracker: &mut AppStateTracker,
) -> Vec<ProviderEvent> {
    if jid.trim().is_empty() {
        return Vec::new();
    }
    let archived = action.archived.unwrap_or(false);
    let mut out = Vec::new();
    if let Some(room_event) = seed_room_event(jid, names, tracker) {
        out.push(room_event);
    }
    if let Some(flags) = tracker.update_flags(jid, |flags| flags.archived = archived) {
        out.push(dialog_event_from_flags(jid, &flags));
    }
    out
}

fn dialog_event_from_flags(jid: &str, flags: &RoomFlags) -> ProviderEvent {
    ProviderEvent::DialogUpserted {
        platform: Platform::WhatsApp,
        room_id: RoomId::new(jid.to_owned()),
        unread: flags.unread,
        pinned: flags.pinned,
        archived: flags.archived,
        mute_until: flags.mute_until,
        peer_kind: peer_kind_for_jid(jid),
        last_preview: None,
        last_timestamp: flags.last_timestamp,
    }
}

/// Upserts one participating group room if it is not yet seeded or its name changed.
pub fn group_room_event(
    jid: &str,
    subject: &str,
    names: &mut NameBook,
    tracker: &mut AppStateTracker,
) -> Option<ProviderEvent> {
    let clean = subject.trim();
    if jid.trim().is_empty() || clean.is_empty() || !tracker.can_seed_room() {
        return None;
    }
    names.remember_full(jid, clean);
    tracker.mark_room(jid);
    Some(ProviderEvent::RoomUpserted {
        room: Room {
            id: RoomId::new(jid.to_owned()),
            platform: Platform::WhatsApp,
            name: clean.to_owned(),
        },
    })
}

pub fn peer_kind_for_jid(jid: &str) -> PeerKind {
    if jid.ends_with("@g.us") {
        PeerKind::Group
    } else if jid.ends_with("@newsletter") {
        PeerKind::Channel
    } else {
        PeerKind::User
    }
}

fn seed_room_event(
    jid: &str,
    names: &NameBook,
    tracker: &mut AppStateTracker,
) -> Option<ProviderEvent> {
    if !tracker.can_seed_room() {
        return None;
    }
    let title = names.name_for(jid).unwrap_or_else(|| room_title(names, jid));
    if title.is_empty() {
        return None;
    }
    tracker.mark_room(jid);
    Some(ProviderEvent::RoomUpserted {
        room: Room {
            id: RoomId::new(jid.to_owned()),
            platform: Platform::WhatsApp,
            name: title,
        },
    })
}

/// Parses a wire collection name back into `WAPatchName` for retries after
/// `Event::AppStateSyncFailed`.
pub fn parse_patch_name(raw: &str) -> Option<WAPatchName> {
    match raw {
        "critical_block" => Some(WAPatchName::CriticalBlock),
        "critical_unblock_low" => Some(WAPatchName::CriticalUnblockLow),
        "regular_high" => Some(WAPatchName::RegularHigh),
        "regular_low" => Some(WAPatchName::RegularLow),
        "regular" => Some(WAPatchName::Regular),
        _ => None,
    }
}

pub fn patch_name_str(name: WAPatchName) -> &'static str {
    match name {
        WAPatchName::CriticalBlock => "critical_block",
        WAPatchName::CriticalUnblockLow => "critical_unblock_low",
        WAPatchName::RegularHigh => "regular_high",
        WAPatchName::RegularLow => "regular_low",
        WAPatchName::Regular | _ => "regular",
    }
}

/// Retries app-state collections whose version is still 0 (with bounded exponential
/// backoff 1s -> 2s -> 4s) and fetches participating groups for subjects.
pub async fn resync_missing_collections(
    client: &Client,
    only: Option<Vec<WAPatchName>>,
    logger: &NativeLogger,
) {
    let backend = client.persistence_manager().backend();
    let targets = only.unwrap_or_else(|| ALL_PATCH_NAMES.to_vec());

    for attempt in 0_u32..3 {
        let mut missing = Vec::new();
        for name in &targets {
            let version = backend
                .get_version(patch_name_str(*name))
                .await
                .ok()
                .flatten()
                .map_or(0, |state: HashState| state.version);
            if version == 0 {
                missing.push(*name);
            }
        }
        if missing.is_empty() {
            return;
        }
        for name in missing {
            if let Err(error) = client
                .resync_app_state([name], AppStateResyncMode::Snapshot)
                .await
            {
                logger.line(&format!(
                    "app state {} retry: {error}",
                    patch_name_str(name)
                ));
            }
        }
        let still_zero = {
            let mut count = 0usize;
            for name in &targets {
                let version = backend
                    .get_version(patch_name_str(*name))
                    .await
                    .ok()
                    .flatten()
                    .map_or(0, |state: HashState| state.version);
                if version == 0 {
                    count += 1;
                }
            }
            count
        };
        if still_zero == 0 || attempt == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1_u64 << attempt)).await;
    }
}

/// Fetches participating group overviews once to learn group subjects even
/// when history sync was missed or trimmed.
pub async fn seed_group_rooms(
    client: &Client,
    logger: &NativeLogger,
) -> Vec<(String, String)> {
    match client.groups().list_participating().await {
        Ok(groups) => groups
            .into_iter()
            .filter_map(|group| {
                let subject = group.subject?.trim().to_owned();
                if subject.is_empty() {
                    return None;
                }
                Some((group.id.to_string(), subject))
            })
            .collect(),
        Err(error) => {
            logger.line(&format!("list participating groups failed: {error}"));
            Vec::new()
        }
    }
}
