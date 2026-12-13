//! On-demand history tracking, throttling, and guaranteed settlement (`T-50`).
//!
//! Mirrors `sidecar-go/history.go` and enforces `chat_core::fetch_history_throttled`
//! + `chat_core::fetch_history_settles` so every scroll-up request settles once.

use std::collections::{BTreeMap, VecDeque};

use chat_core::{
    FetchOutcome, Platform, ProviderEvent, RoomId, fetch_history_settles, fetch_history_throttled,
};

/// Deadline for one on-demand history peer request before settling with 0 rows.
pub const HISTORY_FETCH_TIMEOUT_MS: i64 = 15_000;
/// Minimum interval between on-demand requests for the same room.
pub const HISTORY_ROOM_WINDOW_MS: i64 = 5_000;
/// Sliding minute cap across all rooms so burst scrolling cannot flood the phone.
pub const HISTORY_GLOBAL_WINDOW_MS: i64 = 60_000;
pub const HISTORY_MINUTE_CAP: u32 = 20;

/// Oldest observed message per room, used as the anchor for WhatsApp
/// `HISTORY_SYNC_ON_DEMAND` peer data operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OldestCursor {
    pub id: String,
    pub from_me: bool,
    pub timestamp_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingFetch {
    deadline_ms: i64,
}

/// Action returned by [`HistoryFetchTracker::begin_fetch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchPlan {
    /// Proceed with `client.fetch_message_history` using this anchor.
    Request(OldestCursor),
    /// Immediately settle `HistoryFetchDone` with 0 rows (throttled, duplicate, or no anchor).
    SettleZero,
}

/// Tracks per-room oldest cursors and in-flight on-demand history requests.
#[derive(Debug, Default)]
pub struct HistoryFetchTracker {
    oldest: BTreeMap<RoomId, OldestCursor>,
    pending: BTreeMap<RoomId, PendingFetch>,
    recent_global: VecDeque<i64>,
    last_room_ms: BTreeMap<RoomId, i64>,
}

impl HistoryFetchTracker {
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn record_message(&mut self, room: &RoomId, id: &str, from_me: bool, timestamp_ms: i64) {
        if id.is_empty() || timestamp_ms <= 0 {
            return;
        }
        let replace = match self.oldest.get(room) {
            None => true,
            Some(existing) => timestamp_ms < existing.timestamp_ms,
        };
        if replace {
            self.oldest.insert(
                room.clone(),
                OldestCursor {
                    id: id.to_owned(),
                    from_me,
                    timestamp_ms,
                },
            );
        }
    }

    fn prune_recent(&mut self, now_ms: i64) {
        let cutoff = now_ms.saturating_sub(HISTORY_GLOBAL_WINDOW_MS);
        while self
            .recent_global
            .front()
            .is_some_and(|ts| *ts < cutoff)
        {
            self.recent_global.pop_front();
        }
    }

    /// Evaluates whether an incoming `FetchHistory` request may proceed or must
    /// settle immediately with 0 rows, honoring `fetch_history_throttled`.
    pub fn begin_fetch(&mut self, room: &RoomId, now_ms: i64) -> FetchPlan {
        if self.pending.contains_key(room) {
            return FetchPlan::SettleZero;
        }
        self.prune_recent(now_ms);
        let last_room = self
            .last_room_ms
            .get(room)
            .copied()
            .unwrap_or_else(|| now_ms.saturating_sub(HISTORY_ROOM_WINDOW_MS));
        let recent_count = u32::try_from(self.recent_global.len()).unwrap_or(u32::MAX);
        if fetch_history_throttled(
            last_room,
            now_ms,
            HISTORY_ROOM_WINDOW_MS,
            recent_count,
            HISTORY_MINUTE_CAP,
        ) {
            return FetchPlan::SettleZero;
        }
        let Some(cursor) = self.oldest.get(room).cloned() else {
            return FetchPlan::SettleZero;
        };
        self.recent_global.push_back(now_ms);
        self.last_room_ms.insert(room.clone(), now_ms);
        self.pending.insert(
            room.clone(),
            PendingFetch {
                deadline_ms: now_ms.saturating_add(HISTORY_FETCH_TIMEOUT_MS),
            },
        );
        FetchPlan::Request(cursor)
    }

    /// Cancels and settles a pending fetch immediately (for example on RPC error).
    pub fn fail_pending(&mut self, room: &RoomId) -> Option<ProviderEvent> {
        if self.pending.remove(room).is_some()
            && fetch_history_settles(false, FetchOutcome::Failed)
        {
            Some(settle_event(room.clone(), 0))
        } else {
            None
        }
    }

    /// Settles every pending fetch touched by an `ON_DEMAND` HistorySync chunk.
    pub fn settle_on_demand(
        &mut self,
        row_counts: &BTreeMap<RoomId, usize>,
    ) -> Vec<ProviderEvent> {
        let mut settled = Vec::new();
        for (room, rows) in row_counts {
            if self.pending.remove(room).is_some()
                && fetch_history_settles(false, FetchOutcome::Done)
            {
                let count = u32::try_from(*rows).unwrap_or(u32::MAX);
                settled.push(settle_event(room.clone(), count));
            }
        }
        settled
    }

    /// Settles all pending requests whose deadline passed using
    /// `chat_core::fetch_history_settles`.
    pub fn sweep_expired(&mut self, now_ms: i64) -> Vec<ProviderEvent> {
        let expired: Vec<RoomId> = self
            .pending
            .iter()
            .filter(|(_, entry)| now_ms >= entry.deadline_ms)
            .map(|(room, _)| room.clone())
            .collect();
        let mut events = Vec::with_capacity(expired.len());
        for room in expired {
            if self.pending.remove(&room).is_some()
                && fetch_history_settles(false, FetchOutcome::Timeout)
            {
                events.push(settle_event(room, 0));
            }
        }
        events
    }

    pub fn clear(&mut self) {
        self.pending.clear();
        self.oldest.clear();
        self.recent_global.clear();
        self.last_room_ms.clear();
    }
}

pub fn settle_event(room_id: RoomId, rows: u32) -> ProviderEvent {
    ProviderEvent::HistoryFetchDone {
        platform: Platform::WhatsApp,
        room_id,
        rows,
    }
}
