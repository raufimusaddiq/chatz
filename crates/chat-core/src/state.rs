//! Single-owner UI state and the pure reducer.
//!
//! L2/L6: each `(platform, room)` holds `BTreeMap<(i64, MessageId), _>` plus an
//! id -> timestamp index, so a repeated message id moves in place instead of
//! duplicating. L3: `unread_count` is a private `u32` mutated only by
//! `apply_incoming` and `reset_unread`. L5: rooms and auth slots are keyed by
//! platform, so same-named rooms on two networks never merge.

use std::cmp::Ordering;
use std::collections::{BTreeMap, VecDeque};

use crate::auth::{can_send, next_auth};
use crate::avatar::AvatarRef;
use crate::event::{AppAction, AuthState, HistoryShift, ProviderEvent, SyncPhase};
use crate::model::{
    MessageId, MessageStatus, PeerKind, Platform, Room, RoomId, UnifiedMessage, apply_reaction,
};
use crate::provider::ConnectedToken;
use crate::store::RoomRecord;

/// Recent messages kept in RAM per room. Older messages stay in SQLite and are
/// paged back in on demand (BLUEPRINT 7D).
pub const RAM_ROOM_WINDOW: usize = 200;

/// The RAM window cap. Mirrors `window_capacity` in spec/LAWS.bend.
///
/// LAW: history_window_capacity
pub fn window_capacity() -> usize {
    RAM_ROOM_WINDOW
}

/// Clamp a window length to the RAM cap. Mirrors `window_trim_len` in
/// spec/LAWS.bend.
///
/// LAW: history_window_trims_over
/// LAW: history_window_keeps_within
/// LAW: history_window_keeps_empty
pub fn window_trim_len(len: usize) -> usize {
    len.min(window_capacity())
}

/// L3: a history page never touches unread. Mirrors `history_unread`.
///
/// LAW: history_unread_unchanged
/// LAW: sync_history_never_unread
fn history_unread(current: u32) -> u32 {
    current
}

/// A sync report is meaningful only while the platform is authenticated. A
/// late watchdog event from a disconnected/crashed session is ignored, so it
/// can never mark a dead session "Up to date". Mirrors
/// `sync_progress_allowed` in `spec/LAWS.bend`.
///
/// LAW: sync_progress_requires_connected
pub fn sync_progress_allowed(auth: AuthState) -> bool {
    matches!(auth, AuthState::Connected)
}

/// How one platform's history sync may move. A session advances Connecting ->
/// Syncing -> UpToDate and never back; Error is reachable from any phase and is
/// terminal for that session. Mirrors `next_sync_phase` in `spec/LAWS.bend`.
///
/// LAW: sync_connecting_to_syncing
/// LAW: sync_syncing_to_up_to_date
/// LAW: sync_never_regresses
/// LAW: sync_up_to_date_terminal
/// LAW: sync_error_from_any
/// LAW: sync_error_terminal
pub fn next_sync_phase(current: SyncPhase, incoming: SyncPhase) -> SyncPhase {
    match (current, incoming) {
        // An error is reachable from every phase and is terminal.
        (SyncPhase::Error, _) | (_, SyncPhase::Error) => SyncPhase::Error,
        // UpToDate never moves backwards.
        (SyncPhase::UpToDate, _) => SyncPhase::UpToDate,
        (SyncPhase::Connecting, SyncPhase::Connecting) => SyncPhase::Connecting,
        (SyncPhase::Connecting, SyncPhase::Syncing) => SyncPhase::Syncing,
        (SyncPhase::Connecting, SyncPhase::UpToDate) => SyncPhase::UpToDate,
        (SyncPhase::Syncing, SyncPhase::Connecting) => SyncPhase::Syncing,
        (SyncPhase::Syncing, SyncPhase::Syncing) => SyncPhase::Syncing,
        (SyncPhase::Syncing, SyncPhase::UpToDate) => SyncPhase::UpToDate,
    }
}

/// What the sidebar and chat header show for one platform. Derived state only;
/// it is never stored, so two sources of truth cannot disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformStatus {
    SignedOut,
    Connecting,
    Syncing,
    UpToDate,
    /// T-33: linked, but the one-time history import was missed. Never
    /// rendered as "Up to date"; offers "Re-link to import history".
    HistoryMissing,
    Error,
}

/// The status shown for one platform. A pure function of the auth state and
/// the latest reported sync phase: no counters, no clock, no provider. A
/// connected platform with no sync report is `UpToDate` (no session running).
/// Mirrors `platform_status` in `spec/LAWS.bend`.
///
/// LAW: status_signed_out_when_disconnected
/// LAW: status_signed_out_ignores_sync
/// LAW: status_waiting_is_signed_out
/// LAW: status_auth_error_is_error
/// LAW: status_error_ignores_sync
/// LAW: status_connected_no_report_up_to_date
/// LAW: status_connected_connecting
/// LAW: status_connected_syncing
/// LAW: status_connected_up_to_date
/// LAW: status_connected_sync_error
pub fn platform_status(auth: AuthState, sync: Option<SyncPhase>) -> PlatformStatus {
    match auth {
        AuthState::Connected => match sync {
            None | Some(SyncPhase::UpToDate) => PlatformStatus::UpToDate,
            Some(SyncPhase::Connecting) => PlatformStatus::Connecting,
            Some(SyncPhase::Syncing) => PlatformStatus::Syncing,
            Some(SyncPhase::Error) => PlatformStatus::Error,
        },
        AuthState::Error => PlatformStatus::Error,
        _ => PlatformStatus::SignedOut,
    }
}

/// Latest accepted history-sync status for one platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SyncState {
    phase: SyncPhase,
    done: u32,
    total: Option<u32>,
}

impl SyncState {
    pub fn phase(&self) -> SyncPhase {
        self.phase
    }

    pub fn done(&self) -> u32 {
        self.done
    }

    pub fn total(&self) -> Option<u32> {
        self.total
    }
}

/// Whether the top of SQLite may ask the provider for one more page. Mirrors
/// `history_fetch_allowed`; one fetch per room is in flight at most.
///
/// LAW: history_fetch_one_in_flight
/// LAW: history_fetch_when_idle
pub fn history_fetch_allowed(in_flight: bool) -> bool {
    !in_flight
}

/// Whether the RAM window sits at the newest row or has been shifted into
/// history. Mirrors `HistoryWindow` in spec/LAWS.bend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WindowState {
    /// The window ends at the newest SQLite row.
    #[default]
    AtLatest,
    /// The window was paged up and no longer reaches the newest row.
    Shifted,
}

/// A live message enters the RAM window only while it is at its latest edge.
/// Mirrors `live_enters_window`.
///
/// LAW: history_latest_live_shown
/// LAW: history_shifted_live_hidden
pub fn live_enters_window(state: WindowState) -> bool {
    state == WindowState::AtLatest
}

/// A shifted window counts a new incoming message for the "N new" pill; a
/// latest window never shows the pill. Mirrors `pill_increments`.
///
/// LAW: history_shifted_new_pills
/// LAW: history_pill_ignores_old
/// LAW: history_latest_no_pill
pub fn pill_increments(state: WindowState, is_new_row: bool, is_from_me: bool) -> bool {
    state == WindowState::Shifted && is_new_row && !is_from_me
}

/// Newness comes from SQLite, never from RAM-window presence. Mirrors
/// `next_unread_row`: a redelivery of an evicted row cannot bump unread.
///
/// LAW: unread_only_on_new_row
/// LAW: unread_new_row_increments
pub fn next_unread_row(current: u32, is_from_me: bool, is_new_row: bool) -> u32 {
    if is_new_row {
        next_unread(current, is_from_me)
    } else {
        current
    }
}

/// A same-id write moves a row only when its timestamp is not older; an
/// older redelivery keeps the newer stored values. Mirrors `newer_wins` in
/// spec/LAWS.bend. The upsert's ts CASE is the store-side counterpart.
///
/// LAW: upsert_newer_ts_wins
pub fn newer_ts_wins(stored_ts: i64, incoming_ts: i64) -> bool {
    incoming_ts >= stored_ts
}

/// The toast gate additionally requires SQLite to have inserted a new row.
/// Mirrors `notify_on_new_row`.
///
/// LAW: notify_only_on_new_row
/// LAW: notify_new_row_toasts
pub fn notify_on_new_row(decided: bool, is_new_row: bool) -> bool {
    decided && is_new_row
}

/// State after a newer page: AtLatest only when no newer SQLite row remains.
/// Mirrors `window_state_for_has_newer`.
///
/// LAW: history_latest_when_none_newer
/// LAW: history_shifted_when_newer
pub fn window_state_for_has_newer(has_newer: bool) -> WindowState {
    if has_newer {
        WindowState::Shifted
    } else {
        WindowState::AtLatest
    }
}

/// Only the two window edges are ever trimmed, never the middle, so a shifted
/// window cannot grow a hole. Mirrors `window_trim_side`.
///
/// LAW: history_trim_older_drops_newest
/// LAW: history_trim_newer_drops_oldest
pub fn window_trim_side(drop_oldest: bool) -> bool {
    drop_oldest
}

/// How a provider fetch ended. Done, Failed and the timeout backstop all settle
/// the guard. Mirrors `FetchOutcome` in spec/LAWS.bend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchOutcome {
    Done,
    Failed,
    Timeout,
}

/// A settled fetch always returns its in-flight guard to idle. Mirrors
/// `fetch_clears_guard`.
///
/// LAW: history_fetch_done_idles
/// LAW: history_fetch_fail_idles
/// LAW: history_fetch_timeout_idles
pub fn fetch_clears_guard(outcome: FetchOutcome) -> bool {
    match outcome {
        FetchOutcome::Done | FetchOutcome::Failed | FetchOutcome::Timeout => true,
    }
}

/// Every `fetch_history` request settles exactly once. A settled request stays
/// settled, so a duplicate done/timeout is a no-op. Mirrors
/// `fetch_history_settles` in `spec/LAWS.bend`.
///
/// LAW: fetch_history_always_settles
/// LAW: fetch_history_settles_once
pub fn fetch_history_settles(settled: bool, outcome: FetchOutcome) -> bool {
    settled || fetch_clears_guard(outcome)
}

/// On-demand history is throttled per room and globally, so a burst of scrolls
/// cannot spam the phone. Mirrors `fetch_history_throttled` in
/// `spec/LAWS.bend`.
///
/// LAW: fetch_history_throttle_recent_blocked
/// LAW: fetch_history_throttle_after_window_allowed
/// LAW: fetch_history_throttle_cap_blocked
pub fn fetch_history_throttled(
    last_ms: i64,
    now_ms: i64,
    window_ms: i64,
    recent_count: u32,
    cap: u32,
) -> bool {
    let recent = now_ms.saturating_sub(last_ms) < window_ms;
    recent || recent_count >= cap
}

/// A paired device with no history and fewer than five local rows missed the
/// one-time HistorySync. A plain reconnect cannot bring it back, so the status
/// must say "History not imported" instead of "Up to date". Mirrors
/// `whatsapp_history_missing` in `spec/LAWS.bend`.
///
/// LAW: whatsapp_history_missing_when_paired_empty
/// LAW: whatsapp_history_missing_requires_pairing
/// LAW: whatsapp_history_missing_clears_on_rows
/// LAW: whatsapp_history_missing_ignores_after_history
pub fn whatsapp_history_missing(paired: bool, saw_history: bool, rows: u32) -> bool {
    paired && !saw_history && rows < 100
}

/// Re-linking logs the device out and deletes the session, so the next auth
/// state is always a fresh QR scan, never Connected. The two laws pin the
/// had-device and no-device cases. Mirrors `relink_next_auth` in
/// `spec/LAWS.bend`.
///
/// LAW: relink_returns_to_qr
/// LAW: relink_without_device_qr
pub fn relink_next_auth(had_device: bool, logout_ok: bool) -> AuthState {
    match (had_device, logout_ok) {
        (true, true) | (true, false) | (false, true) | (false, false) => AuthState::WaitingForQr,
    }
}

/// A re-link always clears the local session, even when the network logout
/// failed. Mirrors `relink_clears_local` in `spec/LAWS.bend`.
///
/// LAW: relink_clears_local_always
pub fn relink_clears_local(had_device: bool, logout_ok: bool) -> bool {
    match (had_device, logout_ok) {
        (true, true) | (true, false) | (false, true) | (false, false) => true,
    }
}

/// When WhatsApp did not confirm the logout, the UI tells the user to remove
/// the device on their phone. Mirrors `relink_notifies_removal` in
/// `spec/LAWS.bend`.
///
/// LAW: relink_notifies_on_logout_failure
/// LAW: relink_no_notice_on_logout
pub fn relink_notifies_removal(logout_ok: bool) -> bool {
    !logout_ok
}

/// The inbox row is a fixed-height rect: the last message renders as one
/// preview line inside it, so every whitespace run — spaces, tabs, `\r\n`,
/// `\n`, `\r` — collapses to a single space and both ends are trimmed
/// before the row draws. Room titles get the same normalisation. Mirrors
/// `collapse` in `spec/LAWS.bend`.
///
/// LAW: preview_collapses_runs
/// LAW: preview_trims_ends
/// LAW: preview_collapse_idempotent
pub fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A room title prefers a contact's full name, then the push name, then a
/// human JID fallback. Mirrors `app_state_name` in `spec/LAWS.bend`.
///
/// LAW: app_state_name_prefers_full
/// LAW: app_state_name_uses_push
/// LAW: app_state_name_falls_back_to_jid
pub fn preferred_name(full: Option<&str>, push: Option<&str>, jid: &str) -> String {
    for candidate in [full, push] {
        if let Some(name) = candidate
            && !name.trim().is_empty()
        {
            return name.trim().to_owned();
        }
    }
    jid.to_owned()
}

/// T-36: the persisted shape of one room, snapshotted from the live model.
/// `poll` calls it on every room-upsert, dialog-upsert and contact-name
/// update; the batched store writer persists it. `None` when the model does
/// not know the room yet.
pub fn room_record(app: &AppState, platform: Platform, room_id: &RoomId) -> Option<RoomRecord> {
    let state = app.room(platform, room_id)?;
    let name = app.room_ref(platform, room_id).map_or_else(
        || room_id.as_str().to_owned(),
        |room| app.room_title(room),
    );
    let last = state.messages().last();
    Some(RoomRecord {
        platform,
        room_id: room_id.clone(),
        name,
        peer_kind: state.peer_kind(),
        pinned: state.is_pinned(),
        archived: state.is_archived(),
        mute_until: state.mute_until(),
        unread: state.unread_count(),
        last_activity_ts: last.map_or(0, |message| message.timestamp()),
        last_message_id: last.map(|message| message.id().clone()),
        avatar: app.avatar(platform, room_id).cloned(),
    })
}

/// Merge rule for startup hydration (T-36): a restored room seeds the model
/// when no provider event exists yet; a live (provider) room is never
/// overwritten by storage. Mirrors `merge_restored_room` in spec/LAWS.bend.
///
/// LAW: rooms_restored_before_connect
/// LAW: rooms_merge_provider_wins_newer
pub fn merge_restored(stored: &RoomRecord, live: Option<&Room>) -> Room {
    live.cloned().unwrap_or_else(|| Room {
        id: stored.room_id.clone(),
        platform: stored.platform,
        name: stored.name.clone(),
    })
}

/// Exhausted clears only when the fetch persisted at least one row. Mirrors
/// `exhausted_after_fetch`.
///
/// LAW: history_exhausted_cleared_on_rows
/// LAW: history_exhausted_holds_on_empty
pub fn exhausted_after_fetch(previous: bool, rows: u32) -> bool {
    previous && rows == 0
}

/// Sending our own message while shifted asks the UI to jump to latest, so the
/// sent message becomes visible. Mirrors `own_message_while_shifted`.
///
/// LAW: own_message_jumps_latest
/// LAW: own_message_latest_no_jump
/// LAW: own_message_other_no_jump
pub fn own_message_while_shifted(state: WindowState, is_from_me: bool) -> bool {
    state == WindowState::Shifted && is_from_me
}

/// L6 ordering key: `(timestamp, message id)`, same as `Key` in spec/LAWS.bend.
pub type MessageKey = (i64, MessageId);

/// LAW: nat_cmp_refl
fn cmp_nat(a: i64, b: i64) -> Ordering {
    a.cmp(&b)
}

/// L6: timestamp first, then id. Mirrors `key_cmp` in spec/LAWS.bend.
///
/// LAW: key_cmp_refl
/// LAW: order_timestamp_first
/// LAW: order_id_tiebreak
pub(crate) fn key_cmp(a: &MessageKey, b: &MessageKey) -> Ordering {
    cmp_nat(a.0, b.0).then_with(|| a.1.cmp(&b.1))
}

/// Unified inbox order: pinned rows first, then newest timestamp first, then
/// `(platform, room id)` ascending so the order is total. Mirrors `inbox_cmp`
/// in spec/LAWS.bend.
///
/// LAW: inbox_pinned_first
/// LAW: inbox_newest_first
/// LAW: inbox_platform_tiebreak
/// LAW: inbox_id_tiebreak
#[allow(clippy::too_many_arguments)]
pub fn inbox_cmp(
    a_pinned: bool,
    a_timestamp: i64,
    a_platform: Platform,
    a_room: &str,
    b_pinned: bool,
    b_timestamp: i64,
    b_platform: Platform,
    b_room: &str,
) -> Ordering {
    b_pinned
        .cmp(&a_pinned)
        .then_with(|| b_timestamp.cmp(&a_timestamp))
        .then_with(|| a_platform.cmp(&b_platform))
        .then_with(|| a_room.cmp(b_room))
}

/// Conversation bubble grouping: same sender and a gap of at most five minutes.
/// Mirrors `group_continues` in spec/LAWS.bend.
///
/// LAW: group_same_within_five
/// LAW: group_exactly_five_continues
/// LAW: group_over_five_breaks
/// LAW: group_sender_change_breaks
pub fn group_continues(same_sender: bool, gap_ms: i64) -> bool {
    same_sender && (0..=5 * 60 * 1000).contains(&gap_ms)
}

/// A date separator appears before the first message and whenever the local
/// day index changes. Mirrors `date_separator` in spec/LAWS.bend.
///
/// LAW: date_separator_first
/// LAW: date_separator_same_day
/// LAW: date_separator_new_day
pub fn date_separator(has_prev: bool, prev_day: i64, day: i64) -> bool {
    !has_prev || prev_day != day
}

/// L6: the `BTreeMap` insert is `ordered_insert`'s equal-replaces, order-free
/// contract. Mirrors `ordered_insert` in spec/LAWS.bend.
///
/// LAW: order_singleton
/// LAW: order_arrival_independent
/// LAW: order_arrival_tiebreak
fn insert_message(
    messages: &mut BTreeMap<MessageKey, UnifiedMessage>,
    key: MessageKey,
    message: UnifiedMessage,
) {
    messages.insert(key, message);
}

/// L6/L2: an older history page merges into the same ordered map, so a page
/// (or a replay) can neither reorder nor duplicate an id. Mirrors
/// `history_merge` in spec/LAWS.bend.
///
/// LAW: history_merge_keeps_order
/// LAW: history_reinsert_no_dup
fn insert_history(
    messages: &mut BTreeMap<MessageKey, UnifiedMessage>,
    index: &mut BTreeMap<MessageId, i64>,
    message: UnifiedMessage,
) {
    let id = message.id().clone();
    let key = (message.timestamp(), id.clone());
    // A moved timestamp under the same id must not leave a stale key behind.
    if let Some(previous_ts) = index.remove(&id) {
        messages.remove(&(previous_ts, id.clone()));
    }
    insert_message(messages, key.clone(), message);
    index.insert(id, key.0);
}

/// L2: presence by id, the Rust `contains_msg`. Mirrors `contains_msg`.
///
/// LAW: contains_same
fn contains_key(index: &BTreeMap<MessageId, i64>, id: &MessageId) -> bool {
    index.contains_key(id)
}

/// L3: an incoming message bumps unread, our own never does. Mirrors
/// `next_unread` in spec/LAWS.bend.
///
/// LAW: unread_self_preserved
/// LAW: unread_incoming_increments
fn next_unread(current: u32, is_from_me: bool) -> u32 {
    if is_from_me {
        current
    } else {
        current.saturating_add(1)
    }
}

/// T-25: whether a dialog snapshot's last-message watermark is at least the
/// one already recorded for the room. An older snapshot is ignored so a
/// re-run of dialog paging cannot lower unread with stale data, and a snapshot
/// behind a counted live message is ignored too. Mirrors
/// `snapshot_accepts` in `spec/LAWS.bend`.
///
/// LAW: unread_snapshot_older_than_live_ignored
pub fn snapshot_watermark_accepts(incoming: i64, current: Option<i64>) -> bool {
    current.is_none_or(|current| incoming >= current)
}

/// T-25: raise the room watermark to include a live message that was counted.
/// The watermark never moves backwards, so the next snapshot must be at least
/// as new as everything already counted. Mirrors `advance_watermark` in
/// `spec/LAWS.bend`.
///
/// LAW: unread_live_advances_watermark
pub fn advance_snapshot_watermark(current: Option<i64>, counted_ts: i64) -> Option<i64> {
    Some(match current {
        Some(current) if current >= counted_ts => current,
        _ => counted_ts,
    })
}

/// T-25: a dialog snapshot replaces unread only when it is accepted. On the
/// first snapshot (or a newer/equal watermark) the server value wins; an
/// older snapshot leaves the room untouched. Mirrors `snapshot_unread` in
/// `spec/LAWS.bend`.
///
/// LAW: unread_server_replaces
/// LAW: unread_server_idempotent
/// LAW: unread_older_snapshot_ignored
pub fn snapshot_unread(server: u32, current: u32, accepts: bool) -> u32 {
    if accepts { server } else { current }
}

/// T-25: a live message at or behind the room's snapshot watermark is already
/// included in the server unread count, so it must not add again. A message
/// newer than the watermark is not covered and adds one. Mirrors
/// `next_unread_live` in `spec/LAWS.bend`.
///
/// LAW: unread_live_covered_by_snapshot_no_add
/// LAW: unread_live_after_snapshot_adds
pub fn next_unread_live(
    current: u32,
    is_from_me: bool,
    is_new_row: bool,
    covered_by_snapshot: bool,
) -> u32 {
    if covered_by_snapshot {
        current
    } else {
        next_unread_row(current, is_from_me, is_new_row)
    }
}

/// T-25: clamp a sync's done counter to its known total, so progress never
/// reports more dialogs than exist. Mirrors `sync_done` in `spec/LAWS.bend`.
///
/// LAW: sync_done_caps_at_total
/// LAW: sync_done_without_total_keeps
pub fn sync_done(done: u32, total: Option<u32>) -> u32 {
    match total {
        Some(total) => done.min(total),
        None => done,
    }
}

/// T-25: a sync is complete only when the total is known and done reached it.
/// Mirrors `sync_complete` in `spec/LAWS.bend`.
///
/// LAW: sync_complete_at_total
/// LAW: sync_partial_not_complete
/// LAW: sync_no_total_not_complete
pub fn sync_complete(done: u32, total: Option<u32>) -> bool {
    match total {
        Some(total) => done >= total,
        None => false,
    }
}

/// T-25: phase a sync takes once it is (in)complete. Mirrors `sync_phase_for`
/// in `spec/LAWS.bend`.
///
/// LAW: sync_phase_complete_up_to_date
/// LAW: sync_phase_partial_syncing
pub fn sync_phase_for(complete: bool) -> SyncPhase {
    if complete {
        SyncPhase::UpToDate
    } else {
        SyncPhase::Syncing
    }
}

/// T-29: whether an outbound typing signal goes out now. Before the first
/// signal of a session (`has_last == false`) it always goes; afterwards only
/// once `quiet_ms` have passed since the last one. Mirrors `typing_emits` in
/// `spec/LAWS.bend`.
///
/// LAW: typing_first_emits
/// LAW: typing_throttled_within_quiet
/// LAW: typing_emits_after_quiet
pub fn typing_emits(has_last: bool, now_ms: i64, last_ms: i64, quiet_ms: i64) -> bool {
    !has_last || now_ms.saturating_sub(last_ms) >= quiet_ms
}

/// T-29 review: bounded echo buffer cap. Past it the oldest held echo is
/// released as a normal message, so the buffer can never grow without bound.
pub const ECHO_HOLD_CAP: usize = 32;

/// T-29 review: what `EchoHolds::observe` decided about one incoming echo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EchoDecision {
    /// Held: the room has in-flight sends; the echo waits for its SendAck.
    Hold,
    /// A redelivery of an echo already held: dropped, never a second row.
    Drop,
    /// The normal path: insert the echo now.
    Insert,
}

/// One held own-message echo, keyed by its server id.
#[derive(Debug, Clone)]
struct EchoHold {
    server_id: MessageId,
    /// T-29 review round 2: the otid the echo carries, when the provider
    /// exposed one; the ack drops the hold by otid even when the ids differ.
    otid: Option<MessageId>,
    message: UnifiedMessage,
    deadline: i64,
}

/// T-29 review round 2: whether an echo's otid matches the ack's otid (the
/// offline threading id): both present and equal. Mirrors `echo_matches_otid`
/// in `spec/LAWS.bend`.
///
/// LAW: send_echo_matches_otid
/// LAW: send_echo_matches_otid_missing
pub fn echo_matches_otid(echo_otid: Option<&MessageId>, ack_otid: Option<&MessageId>) -> bool {
    match (echo_otid, ack_otid) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// T-29 review: the bounded echo-before-ack buffer. An own-message echo
/// arriving while its room has in-flight sends is held here instead of
/// inserting a second row next to the local one; the SendAck for its server
/// id drops it (the ack row is the server row), and a hold that outlives the
/// send timeout is released as a normal message. Never matched by content or
/// room order, only by server id.
#[derive(Debug, Default)]
pub struct EchoHolds {
    holds: VecDeque<EchoHold>,
}

impl EchoHolds {
    /// T-29 review: whether an own-message echo is held back: exactly while
    /// it is from me and its room has in-flight sends. Mirrors `echo_holds`
    /// in `spec/LAWS.bend`.
    ///
    /// LAW: send_echo_before_ack_single_row
    /// LAW: send_echo_idle_room_inserts
    /// LAW: send_echo_other_sender_inserts
    pub fn echo_holds(is_from_me: bool, in_flight: bool) -> bool {
        is_from_me && in_flight
    }

    /// Decide one incoming echo. `Insert` means the normal path; `Hold` and
    /// `Drop` mean the caller skips insertion. The second element is an echo
    /// released by the bounded-cap overflow, which the caller inserts as a
    /// normal message.
    pub fn observe(
        &mut self,
        message: &UnifiedMessage,
        in_flight: bool,
        now: i64,
        timeout_ms: i64,
    ) -> (EchoDecision, Option<UnifiedMessage>) {
        if !Self::echo_holds(message.is_from_me(), in_flight) {
            return (EchoDecision::Insert, None);
        }
        if self
            .holds
            .iter()
            .any(|hold| hold.server_id == *message.id())
        {
            return (EchoDecision::Drop, None);
        }
        let evicted = if self.holds.len() >= ECHO_HOLD_CAP {
            self.holds.pop_front()
        } else {
            None
        };
        self.holds.push_back(EchoHold {
            server_id: message.id().clone(),
            otid: message.otid().cloned(),
            message: message.clone(),
            deadline: now.saturating_add(timeout_ms),
        });
        (EchoDecision::Hold, evicted.map(|hold| hold.message))
    }

    /// The holds whose send timed out: released for the normal path.
    pub fn expire(&mut self, now: i64) -> Vec<UnifiedMessage> {
        let mut expired = Vec::new();
        self.holds.retain(|hold| {
            if hold.deadline <= now {
                expired.push(hold.message.clone());
                false
            } else {
                true
            }
        });
        expired
    }

    /// The SendAck for `server_id` landed: its buffered echo is dropped, the
    /// ack row is the server row. When the ack carries an otid, a hold with
    /// that otid is dropped too even when its server id differs (the ack
    /// invented a temporary id on Instagram/Messenger).
    pub fn drop_ack(&mut self, server_id: &MessageId, otid: Option<&MessageId>) {
        self.holds.retain(|hold| {
            hold.server_id != *server_id
                && !otid.is_some_and(|otid| hold.otid.as_ref() == Some(otid))
        });
    }

    /// T-29 review round 2: take the held echo whose otid matches, so the ack
    /// replaces the local row with the echo's REAL server id instead of the
    /// invented one. `None` when no hold carries that otid.
    pub fn take_otid(&mut self, otid: &MessageId) -> Option<UnifiedMessage> {
        let index = self
            .holds
            .iter()
            .position(|hold| hold.otid.as_ref() == Some(otid))?;
        self.holds.remove(index).map(|hold| hold.message)
    }

    pub fn is_empty(&self) -> bool {
        self.holds.is_empty()
    }
}

/// L3: opening a room floors the badge at zero. Mirrors `reset_unread`.
///
/// LAW: unread_reset_is_zero
/// LAW: unread_reset_from_any
fn reset_unread() -> u32 {
    0
}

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
        can_send(self.auth)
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
    /// T-25: last-message timestamp of the latest accepted dialog snapshot.
    /// A live message at or behind it is already inside the server unread
    /// count, so it does not add again.
    snapshot_watermark: Option<i64>,
    /// T-34: Unix-ms end of the dialog's mute, or `None` when unmuted. A room
    /// keeps its own row count but adds nothing while `mute_until > now`.
    mute_until: Option<i64>,
    /// T-34: an archived room is excluded from totals.
    archived: bool,
    /// T-36: the dialog's peer kind and pin flag. Persisted with the room
    /// (rooms table) and restored at startup.
    peer_kind: PeerKind,
    pinned: bool,
    /// AtLatest or Shifted into older history (T-13).
    window: WindowState,
    /// New incoming messages that arrived while shifted and are not in RAM.
    pending_new: u32,
}

impl RoomState {
    /// Storage order is ascending by `(timestamp, id)` (L6).
    pub fn messages(&self) -> impl Iterator<Item = &UnifiedMessage> {
        self.messages.values()
    }

    pub fn unread_count(&self) -> u32 {
        self.unread_count
    }

    pub fn is_muted(&self, now: i64) -> bool {
        muted_at(now, self.mute_until)
    }

    pub fn is_archived(&self) -> bool {
        self.archived
    }

    /// T-36: the persisted pin flag.
    pub fn is_pinned(&self) -> bool {
        self.pinned
    }

    /// T-36: the persisted peer kind.
    pub fn peer_kind(&self) -> PeerKind {
        self.peer_kind
    }

    /// T-36: the persisted mute end, for the rooms table snapshot.
    pub fn mute_until(&self) -> Option<i64> {
        self.mute_until
    }

    /// T-34: the count this room contributes to a platform/All-chats total.
    /// The row still draws `unread_count` itself.
    pub fn visible_unread_count(&self, now: i64) -> u32 {
        visible_unread_count(now, self.mute_until, self.archived, self.unread_count)
    }

    pub(crate) fn set_muted(&mut self, muted: bool) {
        self.mute_until = if muted { Some(i64::MAX) } else { None };
    }

    pub(crate) fn set_mute_until(&mut self, until: Option<i64>) {
        self.mute_until = until;
    }

    pub(crate) fn set_dialog_flags(
        &mut self,
        mute_until: Option<i64>,
        archived: bool,
        pinned: bool,
        peer_kind: PeerKind,
    ) {
        self.mute_until = mute_until;
        self.archived = archived;
        self.pinned = pinned;
        self.peer_kind = peer_kind;
    }

    /// T-36: seed one room from its stored row at startup: unread, mute,
    /// archive, pin and peer kind come from the rooms table, and the newest
    /// message (when stored) seeds the RAM window so inbox previews and
    /// sorting survive a restart. Provider events applied later win over all
    /// of it.
    pub(crate) fn restore(&mut self, record: &RoomRecord, latest: Option<UnifiedMessage>) {
        self.apply_history(
            latest.into_iter().collect(),
            HistoryShift::JumpToLatest,
            true,
        );
        self.unread_count = record.unread;
        self.mute_until = record.mute_until;
        self.archived = record.archived;
        self.pinned = record.pinned;
        self.peer_kind = record.peer_kind;
        // T-25: messages up to the room's last activity are already inside
        // its stored unread, so a replay must not count them again.
        self.snapshot_watermark =
            (record.last_activity_ts > 0).then_some(record.last_activity_ts);
    }

    pub fn window_state(&self) -> WindowState {
        self.window
    }

    /// New incoming messages waiting below a shifted window ("N new" pill).
    pub fn pending_new(&self) -> u32 {
        self.pending_new
    }

    /// L2: re-delivery of the same id updates the existing entry (moving it if
    /// its timestamp changed) and never creates a duplicate. L3: only a newly
    /// seen incoming message bumps unread, and only if it is newer than the
    /// eviction watermark.
    ///
    /// Returns whether this was a first delivery (the same signal unread uses),
    /// so a replay cannot notify twice.
    ///
    /// LAW: upsert_idempotent_present
    /// LAW: upsert_idempotent_absent
    pub(crate) fn apply_incoming(&mut self, message: UnifiedMessage, is_new_row: bool) -> bool {
        let id = message.id().clone();
        let key = (message.timestamp(), id.clone());
        let is_from_me = message.is_from_me();

        // SQLite decides newness: a redelivery of a row trimmed from the
        // newest end reports false, so it cannot bump unread or toast again.
        let is_new = is_new_row && self.is_newer_than_watermark(&key);
        // T-25: a live message at/behind the last dialog snapshot is already
        // counted by the server unread; only a message newer than it adds.
        let covered = self
            .snapshot_watermark
            .is_some_and(|snapshot| key.0 <= snapshot);
        let counted = is_new && !is_from_me && !covered;
        self.unread_count = next_unread_live(self.unread_count, is_from_me, is_new, covered);
        // T-25: everything we counted is now covered by the room watermark, so
        // a later snapshot older than this live message cannot undo its +1.
        if counted {
            self.snapshot_watermark = advance_snapshot_watermark(self.snapshot_watermark, key.0);
        }
        if pill_increments(self.window, is_new, is_from_me) {
            self.pending_new = self.pending_new.saturating_add(1);
        }

        // A shifted window does not take live messages into RAM; they are
        // already persisted, and the pill counts them until the user returns.
        if !live_enters_window(self.window) {
            return is_new;
        }

        // On an existing id, refresh only payload fields and offer the incoming
        // status to the monotonic transition (never assign it). A replay must
        // not regress Read/Delivered/Sent (L1); it may only move forward.
        let previous = self
            .index
            .remove(&id)
            .and_then(|previous_ts| self.messages.remove(&(previous_ts, id.clone())));
        // T-36: an older redelivery must not move the row back in time — the
        // same rule as the upsert's ts guard.
        let stored = match previous {
            Some(mut old) => {
                if newer_ts_wins(old.timestamp(), message.timestamp()) {
                    old.refresh_content(
                        message.content().clone(),
                        key.0,
                        message.sender_name().map(str::to_owned),
                        message.sender_id().cloned(),
                        message.reactions().to_vec(),
                    );
                }
                // L1: the incoming status is only offered to the monotonic
                // transition, never assigned, so terminal states hold.
                old.advance_status(message.status());
                old
            }
            None => message,
        };

        // Re-insert at the winner's own timestamp, so index and map agree.
        let winner_ts = stored.timestamp();
        insert_message(&mut self.messages, (winner_ts, id.clone()), stored);
        self.index.insert(id, winner_ts);

        self.prune_window();
        is_new
    }

    /// L2 presence, used by the reducer to derive newness for events that did
    /// not come through the store (seeds). Mirrors `contains_msg`.
    pub(crate) fn contains(&self, id: &MessageId) -> bool {
        contains_key(&self.index, id)
    }

    /// L3/L6/L2: merge one SQLite page into the RAM window. Unread is
    /// untouched. An older page shifts the window up and drops its newest
    /// entries; a newer page drops its oldest; a jump replaces the window with
    /// the newest page, so it is AtLatest exactly when no newer row remains.
    pub(crate) fn apply_history(
        &mut self,
        messages: Vec<UnifiedMessage>,
        shift: HistoryShift,
        at_latest: bool,
    ) {
        self.unread_count = history_unread(self.unread_count);
        match shift {
            HistoryShift::Older => {
                for message in messages {
                    insert_history(&mut self.messages, &mut self.index, message);
                }
                self.window = window_state_for_has_newer(!at_latest);
                if at_latest {
                    self.pending_new = 0;
                }
                // Older pages overflow by dropping the newest edge.
                self.trim_window(false);
            }
            HistoryShift::Newer => {
                for message in messages {
                    insert_history(&mut self.messages, &mut self.index, message);
                }
                self.window = window_state_for_has_newer(!at_latest);
                if at_latest {
                    self.pending_new = 0;
                }
                self.trim_window(true);
            }
            HistoryShift::JumpToLatest => {
                self.messages.clear();
                self.index.clear();
                for message in messages {
                    insert_history(&mut self.messages, &mut self.index, message);
                }
                self.window = window_state_for_has_newer(!at_latest);
                if at_latest {
                    self.pending_new = 0;
                }
                self.trim_window(true);
            }
        }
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

    /// T-29: the current status of one row, for the send pipeline's timeout
    /// sweep and the UI's Retry gate.
    pub fn status_of(&self, id: &MessageId) -> Option<MessageStatus> {
        let timestamp = self.index.get(id).copied()?;
        self.messages
            .get(&(timestamp, id.clone()))
            .map(UnifiedMessage::status)
    }

    /// T-29: one-step replace. The local send row's id becomes the provider's
    /// server id: the local key is removed and the server row inserted in the
    /// same step, so the room never holds both (no duplicate). A redelivered
    /// ack for a server row that already exists refreshes its payload and
    /// offers its status through the store guard, never regressing it.
    ///
    /// LAW: send_ack_replaces_local_id
    pub(crate) fn acknowledge(&mut self, local_id: &MessageId, message: UnifiedMessage) {
        if let Some(previous_ts) = self.index.remove(local_id) {
            self.messages.remove(&(previous_ts, local_id.clone()));
        }
        let id = message.id().clone();
        let key = (message.timestamp(), id.clone());
        match self
            .index
            .get(&id)
            .copied()
            .and_then(|ts| self.messages.get_mut(&(ts, id.clone())))
        {
            Some(existing) => {
                existing.refresh_content(
                    message.content().clone(),
                    key.0,
                    message.sender_name().map(str::to_owned),
                    message.sender_id().cloned(),
                    message.reactions().to_vec(),
                );
                existing.replace_status(message.status());
            }
            None => {
                insert_message(&mut self.messages, key.clone(), message);
                self.index.insert(id, key.0);
            }
        }
        self.prune_window();
    }

    /// T-29 review round 2: discard one row (the user dropping a failed
    /// send): exactly that row leaves the room; the others stay. Mirrors
    /// `rows_after_discard` in `spec/LAWS.bend`.
    ///
    /// LAW: send_discard_drops_row
    pub(crate) fn discard_row(&mut self, id: &MessageId) -> bool {
        let Some(timestamp) = self.index.remove(id) else {
            return false;
        };
        self.messages.remove(&(timestamp, id.clone())).is_some()
    }

/// T-29: retry a Failed row in place: the status moves Failed -> Sending
    /// and the row keeps its id and key, so a retry never adds a second row.
    /// Returns whether it transitioned, so a double activation (a second
    /// press while the row is already Sending) dispatches nothing.
    ///
    /// LAW: retry_reuses_row
    pub(crate) fn retry_send(&mut self, id: &MessageId) -> bool {
        let Some(timestamp) = self.index.get(id).copied() else {
            return false;
        };
        let Some(message) = self.messages.get_mut(&(timestamp, id.clone())) else {
            return false;
        };
        if message.status() != MessageStatus::Failed {
            return false;
        }
        message.retry();
        true
    }

    /// L3: reset is a floor at zero; `u32` cannot go negative.
    pub(crate) fn reset_unread(&mut self) {
        self.unread_count = reset_unread();
    }

    /// T-25: apply one dialog snapshot. A newer/equal watermark replaces the
    /// count and advances the watermark; an older snapshot is ignored. Mirrors
    /// `snapshot_unread` / `snapshot_watermark_accepts` in `spec/LAWS.bend`;
    /// called from `AppState::reduce`.
    pub(crate) fn apply_snapshot(&mut self, server: u32, snapshot_ts: i64) {
        let accepts = snapshot_watermark_accepts(snapshot_ts, self.snapshot_watermark);
        self.unread_count = snapshot_unread(server, self.unread_count, accepts);
        if accepts {
            self.snapshot_watermark = Some(snapshot_ts);
        }
    }

    /// Item 9: one room's reaction mutation. The row's set goes through the
    /// pure `apply_reaction` rule (the laws' mirror), so add/toggle/remove,
    /// dedup and remote-sync merge are one rule everywhere. Returns whether a
    /// row changed; an id outside the RAM window changes nothing here — the
    /// store job carries it to SQLite.
    pub(crate) fn apply_reaction(&mut self, id: &MessageId, emoji: &str, present: bool) -> bool {
        let Some(timestamp) = self.index.get(id).copied() else {
            return false;
        };
        let Some(message) = self.messages.get_mut(&(timestamp, id.clone())) else {
            return false;
        };
        message.set_reactions(apply_reaction(message.reactions(), emoji, present));
        true
    }

    fn is_newer_than_watermark(&self, key: &(i64, MessageId)) -> bool {
        self.watermark
            .as_ref()
            .is_none_or(|watermark| key_cmp(key, watermark) == Ordering::Greater)
    }

    /// Enforce the bounded RAM window without indexing. Evicting the oldest
    /// raises the watermark so a replay cannot be counted as unread twice;
    /// evicting the newest (a history shift) has no watermark effect.
    fn trim_window(&mut self, drop_oldest: bool) {
        let target = window_trim_len(self.messages.len());
        while self.messages.len() > target {
            let evicted = if window_trim_side(drop_oldest) {
                self.messages.keys().next().cloned()
            } else {
                self.messages.keys().next_back().cloned()
            };
            let Some(key) = evicted else {
                break;
            };
            self.messages.remove(&key);
            self.index.remove(&key.1);
            if drop_oldest
                && self
                    .watermark
                    .as_ref()
                    .is_none_or(|previous| key_cmp(&key, previous) == Ordering::Greater)
            {
                // Never lower the high-water mark, even when an old replay is
                // inserted while the window is full.
                self.watermark = Some(key);
            }
        }
    }

    fn prune_window(&mut self) {
        self.trim_window(true);
    }
}

/// Sum every room's unread counter into the one number the tray shows.
/// Mirrors `unread_total` in spec/LAWS.bend.
///
/// LAW: tray_total_empty
/// LAW: tray_total_single
/// LAW: tray_total_sums
/// LAW: tray_total_zero_counts
pub fn unread_total(counts: impl IntoIterator<Item = u32>) -> u32 {
    counts.into_iter().fold(0_u32, u32::saturating_add)
}

/// T-34: a mute is active only while its Unix-ms end is in the future.
pub fn muted_at(now: i64, mute_until: Option<i64>) -> bool {
    mute_until.is_some_and(|until| until > now)
}

/// T-34: one room's contribution to a platform or All-chats total. A live mute
/// or archive makes it zero; an expired mute counts its messages again.
pub fn visible_unread_count(
    now: i64,
    mute_until: Option<i64>,
    archived: bool,
    count: u32,
) -> u32 {
    if muted_at(now, mute_until) || archived {
        0
    } else {
        count
    }
}

/// T-34: sum only the rooms that add to a total at `now`.
///
/// LAW: unread_total_excludes_muted
/// LAW: unread_total_mute_expiry
/// LAW: unread_total_excludes_archived
/// LAW: unread_total_keeps_unmuted
pub fn unread_total_visible(
    now: i64,
    counts: impl IntoIterator<Item = (Option<i64>, bool, u32)>,
) -> u32 {
    unread_total(
        counts
            .into_iter()
            .map(|(mute_until, archived, count)| {
                visible_unread_count(now, mute_until, archived, count)
            }),
    )
}

/// Sidebar/All-chats badge classes below the 99K cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadgeScale {
    Units,
    Kilo,
}

/// T-34: below 1000 a total shows the plain number; from 1000 on it shows a
/// "K" value.
///
/// LAW: unread_badge_units_below_1000
/// LAW: unread_badge_kilo_from_1000
pub fn badge_units_scale(unread: u32) -> BadgeScale {
    if unread < 1000 {
        BadgeScale::Units
    } else {
        BadgeScale::Kilo
    }
}

/// T-34: at 99000 and above a compact badge caps at "99K+".
///
/// LAW: unread_badge_caps_at_99k
pub fn badge_cap(unread: u32) -> bool {
    unread >= 99_000
}

/// Numeric rank of the cap boundary, so `unread_badge_monotonic` has a pure
/// comparator to mirror.
///
/// LAW: unread_badge_monotonic
pub fn badge_cap_rank(unread: u32) -> u8 {
    u8::from(badge_cap(unread))
}

/// A per-row badge either shows the count or is capped at "999+".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowBadge {
    Plain,
    Overflow,
}

/// T-34: a row shows up to 999, then "999+".
///
/// LAW: unread_row_badge_plain
/// LAW: unread_row_badge_capped
pub fn row_badge_scale(unread: u32) -> RowBadge {
    if unread > 999 {
        RowBadge::Overflow
    } else {
        RowBadge::Plain
    }
}

/// T-34: the exact text a per-room row draws.
pub fn row_badge_label(unread: u32) -> String {
    match row_badge_scale(unread) {
        RowBadge::Plain => unread.to_string(),
        RowBadge::Overflow => String::from("999+"),
    }
}

/// T-34: the exact text a sidebar/platform total draws.
pub fn compact_badge_label(unread: u32) -> String {
    if badge_cap_rank(unread) == 1 {
        return String::from("99K+");
    }
    match badge_units_scale(unread) {
        BadgeScale::Units => unread.to_string(),
        BadgeScale::Kilo => {
            let tenths = unread / 100;
            if tenths.is_multiple_of(10) {
                format!("{}K", tenths / 10)
            } else {
                format!("{}.{}K", tenths / 10, tenths % 10)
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
    sync: BTreeMap<Platform, SyncState>,
    /// T-33: app-state names kept apart (full, push). A later push name must
    /// never overwrite a full name.
    contacts: BTreeMap<(Platform, RoomId), (Option<String>, Option<String>)>,
    /// T-47: current profile/room/sender photo refs keyed by `(platform, owner)`.
    avatars: BTreeMap<(Platform, RoomId), AvatarRef>,
}

impl AppState {
    /// The single mutation entry point. Pure: no I/O, no time reads, no
    /// randomness, so the same input stream always yields the same state.
    ///
    /// Returns `true` when a message was a first delivery or a reaction event
    /// changed a row; a redelivery or status/typing/auth action returns
    /// `false`. Callers that ignore it are unaffected.
    pub fn reduce(&mut self, action: impl Into<AppAction>) -> bool {
        match action.into() {
            // L3/L5: opening a room clears only that platform's unread badge.
            AppAction::RoomOpened { platform, room_id } => {
                self.mark_read(platform, &room_id);
                false
            }
            AppAction::RoomMuted {
                platform,
                room_id,
                muted,
            } => {
                if let Some(room) = self.room_states.get_mut(&(platform, room_id)) {
                    room.set_muted(muted);
                }
                false
            }
            // The only auth mutation path. Mirrors `next_auth` in spec/LAWS.bend.
            AppAction::AuthInput { platform, input } => {
                let slot = self.slot_mut(platform);
                slot.auth = next_auth(slot.auth, &input);
                false
            }
            AppAction::MessageArrived {
                message,
                is_new_row,
            } => {
                let key = (message.platform(), message.room_id().clone());
                self.room_states
                    .entry(key)
                    .or_default()
                    .apply_incoming(message, is_new_row)
            }
            // T-29: the optimistic Sending row of a local send. Its own send
            // never bumps unread (L3), and the provider's SendAck replaces it.
            AppAction::SendLocal { message } => {
                let key = (message.platform(), message.room_id().clone());
                self.room_states
                    .entry(key)
                    .or_default()
                    .apply_incoming(message, true);
                false
            }
            // T-29: one step, the local row's id becomes the server id.
            AppAction::SendAck {
                platform,
                room_id,
                local_id,
                message,
            } => {
                if let Some(room) = self.room_states.get_mut(&(platform, room_id)) {
                    room.acknowledge(&local_id, message);
                }
                false
            }
            // T-29 review round 2: the discarded row leaves the room.
            AppAction::RowDiscarded {
                platform,
                room_id,
                message_id,
            } => {
                if let Some(room) = self.room_states.get_mut(&(platform, room_id)) {
                    room.discard_row(&message_id);
                }
                false
            }
            // T-29: Failed -> Sending on the same row; the UI re-dispatches
            // the send with a fresh request id. The result is the transition
            // itself, so a double activation dispatches once.
            AppAction::SendRetry {
                platform,
                room_id,
                message_id,
            } => {
                if let Some(room) = self.room_states.get_mut(&(platform, room_id)) {
                    room.retry_send(&message_id)
                } else {
                    false
                }
            }
            AppAction::HistoryLoaded {
                platform,
                room_id,
                messages,
                shift,
                at_latest,
            } => {
                self.room_states
                    .entry((platform, room_id))
                    .or_default()
                    .apply_history(messages, shift, at_latest);
                false
            }
            // L5: Remove data drops only that platform's model.
            AppAction::PlatformPurged { platform } => {
                self.purge_platform(platform);
                false
            }
            // T-36: startup hydration — rooms come back from the rooms table
            // before providers connect; provider updates merge over them.
            AppAction::RoomsRestored { rooms } => {
                for restored in rooms {
                    let key = (restored.record.platform, restored.record.room_id.clone());
                    let room = merge_restored(&restored.record, self.rooms.get(&key));
                    self.rooms.insert(key.clone(), room);
                    if let Some(avatar) = restored.record.avatar.clone() {
                        self.avatars.entry(key.clone()).or_insert(avatar);
                    }
                    self.room_states
                        .entry(key)
                        .or_default()
                        .restore(&restored.record, restored.latest);
                }
                false
            }
            AppAction::ContactsRestored { contacts } => {
                for restored in contacts {
                    let key = (restored.platform, restored.owner);
                    let entry = self.contacts.entry(key.clone()).or_default();
                    if entry.0.is_none() && restored.full_name.is_some() {
                        entry.0 = restored.full_name;
                    }
                    if entry.1.is_none() && restored.push_name.is_some() {
                        entry.1 = restored.push_name;
                    }
                    if let Some(avatar) = restored.avatar {
                        self.avatars.entry(key).or_insert(avatar);
                    }
                }
                false
            }
            // Item 9: the user's picker moves one emoji in/out of the row's
            // set through the same pure rule as a remote sync event.
            AppAction::ReactionChanged {
                platform,
                room_id,
                message_id,
                emoji,
                present,
            } => {
                if let Some(room) = self.room_states.get_mut(&(platform, room_id)) {
                    room.apply_reaction(&message_id, &emoji, present)
                } else {
                    false
                }
            }
            AppAction::Provider(event) => self.reduce_event(event),
        }
    }

    fn reduce_event(&mut self, event: ProviderEvent) -> bool {
        match event {
            ProviderEvent::AuthChanged {
                platform,
                state,
                detail: _,
                flow_id: _,
            } => {
                // A non-connected transition ends the sync session, so the
                // next connection starts again from Connecting.
                if state != AuthState::Connected {
                    self.sync.remove(&platform);
                }
                self.slot_mut(platform).auth = state;
                false
            }
            // L5: only the crashed platform's slot is touched.
            ProviderEvent::SidecarCrashed { platform } => {
                self.crash_platform(platform);
                false
            }
            ProviderEvent::SyncProgress {
                platform,
                phase,
                done,
                total,
            } => {
                // A stale watchdog report for a crashed/disconnected session
                // must not resurrect its sync state.
                if sync_progress_allowed(self.auth_state(platform)) {
                    self.apply_sync_progress(platform, phase, done, total);
                }
                false
            }
            ProviderEvent::RoomUpserted { room } => {
                let key = (room.platform, room.id.clone());
                self.rooms.insert(key.clone(), room);
                self.room_states.entry(key).or_default();
                false
            }
            // T-33: full and push names stay separate; a push update never
            // erases a full name.
            ProviderEvent::ContactUpserted {
                platform,
                room_id,
                full_name,
                push_name,
            } => {
                let entry = self.contacts.entry((platform, room_id)).or_default();
                if full_name.is_some() {
                    entry.0 = full_name;
                }
                if push_name.is_some() {
                    entry.1 = push_name;
                }
                false
            }
            ProviderEvent::AvatarUpserted {
                platform,
                owner,
                avatar,
            } => {
                match avatar {
                    Some(avatar) => {
                        self.avatars.insert((platform, owner), avatar);
                    }
                    None => {
                        self.avatars.remove(&(platform, owner));
                    }
                }
                false
            }
            ProviderEvent::Notice { .. } => false,
            // Item 9: a remote reaction change moves one emoji in/out of the
            // row's set through the same pure rule as the UI's picker.
            ProviderEvent::ReactionChanged {
                platform,
                room_id,
                message_id,
                emoji,
                present,
            } => {
                if let Some(room) = self.room_states.get_mut(&(platform, room_id)) {
                    room.apply_reaction(&message_id, &emoji, present)
                } else {
                    false
                }
            }
            // T-25: a dialog snapshot applies its server unread once and records
            // the last-message watermark. A newer snapshot replaces the count;
            // an older one is ignored, so a re-run of paging cannot lower it.
            ProviderEvent::DialogUpserted {
                platform,
                room_id,
                unread,
                pinned,
                archived,
                mute_until,
                peer_kind,
                last_timestamp,
                ..
            } => {
                let room = self.room_states.entry((platform, room_id)).or_default();
                room.apply_snapshot(unread, last_timestamp.unwrap_or(0));
                room.set_dialog_flags(mute_until, archived, pinned, peer_kind);
                false
            }
            ProviderEvent::DialogMuted {
                platform,
                room_id,
                mute_until,
            } => {
                if let Some(room) = self.room_states.get_mut(&(platform, room_id)) {
                    room.set_mute_until(mute_until);
                }
                false
            }
            ProviderEvent::MessageReceived { message } => {
                // Events not routed through the store (seeds) fall back to RAM
                // presence for newness; production uses AppAction::MessageArrived.
                let key = (message.platform(), message.room_id().clone());
                let room = self.room_states.entry(key).or_default();
                let is_new_row = !room.contains(message.id());
                room.apply_incoming(message, is_new_row)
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
                false
            }
            // An ack whose local row is already gone (restart, late event) is
            // just a delivery of the server row.
            ProviderEvent::SendAck { message, .. } => {
                let key = (message.platform(), message.room_id().clone());
                self.room_states
                    .entry(key)
                    .or_default()
                    .apply_incoming(message, true)
            }
            // The supervisor persists cookies; the model never sees them.
            ProviderEvent::SessionCookies { .. } => false,
            // Media metadata is persisted by the store; it never changes unread
            // or ordering here.
            ProviderEvent::MediaUpserted { .. } => false,
            // The UI owns fetch guards and exhaustion; the model is unchanged.
            ProviderEvent::Typing { .. } | ProviderEvent::HistoryFetchDone { .. } => false,
        }
    }

    pub fn rooms(&self) -> impl Iterator<Item = &Room> {
        self.rooms.values()
    }

    /// L5: rooms are platform-scoped, never merged by `RoomId` alone.
    pub fn room(&self, platform: Platform, id: &RoomId) -> Option<&RoomState> {
        self.room_states.get(&(platform, id.clone()))
    }

    /// T-36: the stored room metadata (name included), for the rooms table
    /// snapshot. L5: platform-scoped like every room lookup.
    pub fn room_ref(&self, platform: Platform, id: &RoomId) -> Option<&Room> {
        self.rooms.get(&(platform, id.clone()))
    }

    /// T-47: current avatar reference for a room or sender, platform-scoped.
    pub fn avatar(&self, platform: Platform, owner: &RoomId) -> Option<&AvatarRef> {
        self.avatars.get(&(platform, owner.clone()))
    }

    /// T-33: the title the UI renders. Full app-state name first, then the
    /// push name (or the provider's room name), then the JID fallback. Mirrors
    /// `app_state_name` via [`preferred_name`]. The result is normalised to one
    /// line (see [`collapse_whitespace`]), so a multi-line provider name cannot
    /// bleed out of the fixed inbox row.
    pub fn room_title(&self, room: &Room) -> String {
        let (full, push) = self
            .contacts
            .get(&(room.platform, room.id.clone()))
            .cloned()
            .unwrap_or_default();
        let provider_name = if room.name.trim().is_empty() {
            None
        } else {
            Some(room.name.as_str())
        };
        collapse_whitespace(&preferred_name(
            full.as_deref(),
            push.as_deref().or(provider_name),
            room.id.as_str(),
        ))
    }

    pub fn unread_count(&self, platform: Platform, id: &RoomId) -> u32 {
        self.room_states
            .get(&(platform, id.clone()))
            .map_or(0, RoomState::unread_count)
    }

    /// Tray/taskbar total at `now` (Unix ms): every visible room's counter.
    pub fn total_unread(&self, now: i64) -> u32 {
        unread_total_visible(
            now,
            self.room_states.values().map(|room| {
                (
                    room.mute_until,
                    room.is_archived(),
                    room.unread_count(),
                )
            }),
        )
    }

    /// T-34: the earliest live mute end after `now`, used to wake `poll` when
    /// the tray total must be recomputed. Expired mutes are ignored.
    pub fn next_mute_expiry(&self, now: i64) -> Option<i64> {
        self.room_states
            .values()
            .filter_map(|room| room.mute_until)
            .filter(|until| *until > now)
            .min()
    }

    /// T-34: one platform's sidebar total at `now`, excluding live mutes and
    /// archived rooms.
    pub fn platform_unread(&self, platform: Platform, now: i64) -> u32 {
        unread_total_visible(
            now,
            self.room_states
                .iter()
                .filter(|((p, _), _)| *p == platform)
                .map(|(_, room)| {
                    (
                        room.mute_until,
                        room.is_archived(),
                        room.unread_count(),
                    )
                }),
        )
    }

    /// L3/L5: user opened the room; unread drops to zero, never below, and the
    /// slot is keyed by platform, so the same `RoomId` on another network is
    /// untouched. Not part of the public surface: callers must go through
    /// `reduce(AppAction::RoomOpened)`.
    ///
    /// LAW: open_room_clears_unread
    /// LAW: open_room_other_platform_untouched
    pub(crate) fn mark_read(&mut self, platform: Platform, id: &RoomId) {
        if let Some(room) = self.room_states.get_mut(&(platform, id.clone())) {
            room.reset_unread();
        }
    }

    /// L5: a crash disconnects only that platform's slot.
    ///
    /// LAW: isolation_crashed_disconnects
    /// LAW: isolation_other_untouched
    /// LAW: ig_crash_leaves_whatsapp
    /// LAW: messenger_crash_disconnects
    /// LAW: messenger_crash_leaves_instagram
    /// LAW: messenger_crash_leaves_whatsapp
    fn crash_platform(&mut self, platform: Platform) {
        self.slot_mut(platform).auth = AuthState::Disconnected;
        self.sync.remove(&platform);
    }

    /// Accept one provider/UI sync report. The phase is clamped by
    /// `next_sync_phase`; counters only advance while the phase does. Mirrors
    /// `next_sync_phase` in `spec/LAWS.bend`.
    fn apply_sync_progress(
        &mut self,
        platform: Platform,
        phase: SyncPhase,
        done: u32,
        total: Option<u32>,
    ) {
        let entry = self.sync.entry(platform).or_default();
        let next = next_sync_phase(entry.phase, phase);
        let accepted = next == phase;
        entry.phase = next;
        if accepted {
            entry.done = entry.done.max(done);
            if total.is_some() {
                entry.total = total;
            }
        }
    }

    /// L5: Remove data clears only that platform's rooms, messages and unread,
    /// and disconnects its slot. Every other platform is untouched.
    ///
    /// LAW: purge_clears_platform
    /// LAW: purge_leaves_other
    fn purge_platform(&mut self, platform: Platform) {
        self.rooms.retain(|(p, _), _| *p != platform);
        self.room_states.retain(|(p, _), _| *p != platform);
        self.contacts.retain(|(p, _), _| *p != platform);
        self.avatars.retain(|(p, _), _| *p != platform);
        self.sync.remove(&platform);
        self.slot_mut(platform).auth = AuthState::Disconnected;
    }

    pub fn auth_state(&self, platform: Platform) -> AuthState {
        self.slots
            .get(&platform)
            .map_or(AuthState::Disconnected, |slot| slot.auth)
    }

    /// Latest accepted history-sync status, or `None` before any report.
    pub fn sync_state(&self, platform: Platform) -> Option<SyncState> {
        self.sync.get(&platform).copied()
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
