//! Single-owner UI state and the pure reducer.
//!
//! L2/L6: each `(platform, room)` holds `BTreeMap<(i64, MessageId), _>` plus an
//! id -> timestamp index, so a repeated message id moves in place instead of
//! duplicating. L3: `unread_count` is a private `u32` mutated only by
//! `apply_incoming` and `reset_unread`. L5: rooms and auth slots are keyed by
//! platform, so same-named rooms on two networks never merge.

use std::collections::BTreeMap;

use crate::auth::next_auth;
use crate::event::{AppAction, AuthState, ProviderEvent};
use crate::model::{MessageId, MessageStatus, Platform, Room, RoomId, UnifiedMessage};
use crate::provider::ConnectedToken;

/// Recent messages kept in RAM per room. Older messages stay in SQLite and are
/// paged back in on demand (BLUEPRINT 7D).
pub const RAM_ROOM_WINDOW: usize = 200;

/// One platform's auth state. Isolated per platform so a crash on one network
/// cannot change another's (L5).
#[derive(Debug, Clone, Copy, Default)]
pub struct PlatformSlot {
    auth: AuthState,
}

impl PlatformSlot {
    pub fn auth(&self) -> AuthState {
        self.auth
    }

    pub fn is_connected(&self) -> bool {
        self.auth == AuthState::Connected
    }
}

/// Messages and unread counter for a single `(platform, room)`.
#[derive(Debug, Default)]
pub struct RoomState {
    messages: BTreeMap<(i64, MessageId), UnifiedMessage>,
    /// id -> timestamp of the stored entry, so re-delivery of an existing id
    /// replaces/moves it instead of inserting a second copy.
    index: BTreeMap<MessageId, i64>,
    unread_count: u32,
    /// Highest key evicted by the RAM window. A replay at or below this key is
    /// history, not a fresh arrival, so it never bumps unread again.
    watermark: Option<(i64, MessageId)>,
}

impl RoomState {
    /// Storage order is ascending by `(timestamp, id)` (L6).
    pub fn messages(&self) -> impl Iterator<Item = &UnifiedMessage> {
        self.messages.values()
    }

    pub fn unread_count(&self) -> u32 {
        self.unread_count
    }

    /// L2: re-delivery of the same id updates the existing entry (moving it if
    /// its timestamp changed) and never creates a duplicate. L3: only a newly
    /// seen incoming message bumps unread, and only if it is newer than the
    /// eviction watermark.
    pub(crate) fn apply_incoming(&mut self, message: UnifiedMessage) {
        let id = message.id().clone();
        let key = (message.timestamp(), id.clone());
        let is_from_me = message.is_from_me();

        // On an existing id, refresh only payload fields and offer the incoming
        // status to the monotonic transition (never assign it). A replay must
        // not regress Read/Delivered/Sent (L1); it may only move forward.
        let previous = self
            .index
            .remove(&id)
            .and_then(|previous_ts| self.messages.remove(&(previous_ts, id.clone())));
        let existed = previous.is_some();
        let stored = match previous {
            Some(mut old) => {
                old.refresh_content(message.content().clone(), key.0);
                // L1: the incoming status is only offered to the monotonic
                // transition, never assigned, so terminal states hold.
                old.advance_status(message.status());
                old
            }
            None => message,
        };

        self.messages.insert(key.clone(), stored);
        self.index.insert(id, key.0);

        if !existed && !is_from_me && self.is_newer_than_watermark(&key) {
            self.unread_count = self.unread_count.saturating_add(1);
        }

        self.prune_window();
    }

    /// L1: late/duplicate status events go through `advance_status`, so they can
    /// never regress the stored status.
    pub(crate) fn advance_status(&mut self, id: &MessageId, next: MessageStatus) {
        if let Some(timestamp) = self.index.get(id).copied()
            && let Some(message) = self.messages.get_mut(&(timestamp, id.clone()))
        {
            message.advance_status(next);
        }
    }

    /// L3: reset is a floor at zero; `u32` cannot go negative.
    pub(crate) fn reset_unread(&mut self) {
        self.unread_count = 0;
    }

    fn is_newer_than_watermark(&self, key: &(i64, MessageId)) -> bool {
        self.watermark
            .as_ref()
            .is_none_or(|watermark| key > watermark)
    }

    /// Enforce the bounded RAM window without indexing. Evictions raise the
    /// watermark so a replay cannot be counted as unread twice.
    fn prune_window(&mut self) {
        while self.messages.len() > RAM_ROOM_WINDOW {
            let Some(oldest) = self.messages.keys().next().cloned() else {
                break;
            };
            self.messages.remove(&oldest);
            self.index.remove(&oldest.1);
            // Never lower the high-water mark, even when an old replay is
            // inserted while the window is full.
            if self
                .watermark
                .as_ref()
                .is_none_or(|previous| &oldest > previous)
            {
                self.watermark = Some(oldest);
            }
        }
    }
}

/// The whole UI model. Owned exclusively by the UI thread; never wrapped in
/// `Arc<Mutex<_>>` or `RefCell` (BLUEPRINT 7B).
#[derive(Debug, Default)]
pub struct AppState {
    rooms: BTreeMap<(Platform, RoomId), Room>,
    room_states: BTreeMap<(Platform, RoomId), RoomState>,
    slots: BTreeMap<Platform, PlatformSlot>,
}

impl AppState {
    /// The single mutation entry point. Pure: no I/O, no time reads, no
    /// randomness, so the same input stream always yields the same state.
    pub fn reduce(&mut self, action: impl Into<AppAction>) {
        match action.into() {
            // L3/L5: opening a room clears only that platform's unread badge.
            AppAction::RoomOpened { platform, room_id } => {
                self.mark_read(platform, &room_id);
            }
            // The only auth mutation path. Mirrors `next_auth` in spec/LAWS.bend.
            AppAction::AuthInput { platform, input } => {
                let slot = self.slot_mut(platform);
                slot.auth = next_auth(slot.auth, &input);
            }
            AppAction::Provider(event) => self.reduce_event(event),
        }
    }

    fn reduce_event(&mut self, event: ProviderEvent) {
        match event {
            ProviderEvent::AuthChanged {
                platform,
                state,
                detail: _,
            } => {
                self.slot_mut(platform).auth = state;
            }
            // L5: only the crashed platform's slot is touched.
            ProviderEvent::SidecarCrashed { platform } => {
                self.slot_mut(platform).auth = AuthState::Disconnected;
            }
            ProviderEvent::RoomUpserted { room } => {
                let key = (room.platform, room.id.clone());
                self.rooms.insert(key.clone(), room);
                self.room_states.entry(key).or_default();
            }
            ProviderEvent::MessageReceived { message } => {
                let key = (message.platform(), message.room_id().clone());
                self.room_states
                    .entry(key)
                    .or_default()
                    .apply_incoming(message);
            }
            ProviderEvent::MessageStatusUpdated {
                platform,
                room_id,
                message_id,
                status,
            } => {
                if let Some(room) = self.room_states.get_mut(&(platform, room_id)) {
                    room.advance_status(&message_id, status);
                }
            }
            ProviderEvent::Typing { .. } => {}
        }
    }

    pub fn rooms(&self) -> impl Iterator<Item = &Room> {
        self.rooms.values()
    }

    /// L5: rooms are platform-scoped, never merged by `RoomId` alone.
    pub fn room(&self, platform: Platform, id: &RoomId) -> Option<&RoomState> {
        self.room_states.get(&(platform, id.clone()))
    }

    pub fn unread_count(&self, platform: Platform, id: &RoomId) -> u32 {
        self.room_states
            .get(&(platform, id.clone()))
            .map_or(0, RoomState::unread_count)
    }

    /// L3: user opened the room; unread drops to zero, never below. Not part of
    /// the public surface: callers must go through `reduce(AppAction::RoomOpened)`.
    pub(crate) fn mark_read(&mut self, platform: Platform, id: &RoomId) {
        if let Some(room) = self.room_states.get_mut(&(platform, id.clone())) {
            room.reset_unread();
        }
    }

    pub fn auth_state(&self, platform: Platform) -> AuthState {
        self.slots
            .get(&platform)
            .map_or(AuthState::Disconnected, |slot| slot.auth)
    }

    pub fn platform_slot(&self, platform: Platform) -> Option<&PlatformSlot> {
        self.slots.get(&platform)
    }

    /// L4: the only way to obtain a [`ConnectedToken`]. The returned token
    /// borrows this `AppState`, so it cannot be held across `reduce()`; there is
    /// no way to send while disconnected or after a disconnect.
    pub fn connected<P>(&self, platform: Platform) -> Option<ConnectedToken<'_, P>> {
        let slot = self.slots.get(&platform)?;
        if slot.is_connected() {
            Some(ConnectedToken::grant(platform, slot))
        } else {
            None
        }
    }

    fn slot_mut(&mut self, platform: Platform) -> &mut PlatformSlot {
        self.slots.entry(platform).or_default()
    }
}
