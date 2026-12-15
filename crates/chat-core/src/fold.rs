//! Fold navigation: the private list/expanded view, its return anchor, and
//! the named Next-Unread row. Pure helpers only; the UI owns the state, the
//! reducer still owns unread. This module never opens a room.

use crate::model::{Platform, RoomId};

/// Owned room identity for fold anchors and Next-Unread binding. The display
/// name is never part of the key, so two same-named rooms on different
/// providers stay distinct.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FoldRoomKey {
    pub platform: Platform,
    pub room: RoomId,
}

impl FoldRoomKey {
    pub fn new(platform: Platform, room: RoomId) -> Self {
        Self { platform, room }
    }
}

/// The list context to restore when an expanded room folds back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoldReturnAnchor {
    pub filter: Option<Platform>,
    pub query: String,
    pub room_key: Option<FoldRoomKey>,
    pub room_cursor: usize,
    pub scroll_offset_rows: usize,
}

/// Private fold view: the unified list, or one room expanded in its place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldView {
    List,
    Expanded,
}

/// One row's fold-relevant facts, in existing inbox order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoldRowFacts {
    pub key: FoldRoomKey,
    pub unread: u32,
    pub muted: bool,
    pub archived: bool,
}

/// LAW: fold_open_expands
/// LAW: fold_search_open_expands
/// LAW: fold_back_collapses
/// LAW: fold_back_in_list_stays
/// LAW: fold_timer_never_advances
/// LAW: fold_receipt_never_advances
/// LAW: fold_incoming_never_advances
pub fn fold_expand(view: FoldView, signal: FoldSignal) -> FoldView {
    match signal {
        FoldSignal::Open | FoldSignal::SearchOpen => FoldView::Expanded,
        FoldSignal::Back => match view {
            FoldView::Expanded => FoldView::List,
            FoldView::List => FoldView::List,
        },
        FoldSignal::Timer | FoldSignal::Receipt | FoldSignal::Incoming => view,
    }
}

/// What may move the fold view. Only explicit user activation expands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldSignal {
    Open,
    SearchOpen,
    Back,
    Timer,
    Receipt,
    Incoming,
}

/// LAW: fold_collapse_keeps_anchor
/// LAW: fold_anchor_round_trip
/// LAW: fold_collapse_in_list_keeps_anchor
pub fn fold_collapse(view: FoldView, anchor: FoldReturnAnchor) -> (FoldView, FoldReturnAnchor) {
    (fold_expand(view, FoldSignal::Back), anchor)
}

/// LAW: fold_same_name_distinct_keys
/// LAW: fold_same_key_matches
/// LAW: fold_same_name_same_room_other_platform
pub fn fold_room_key_eq(a: &FoldRoomKey, b: &FoldRoomKey) -> bool {
    a.platform == b.platform && a.room == b.room
}

/// LAW: fold_muted_never_next
/// LAW: fold_archived_never_next
/// LAW: fold_read_never_next
/// LAW: fold_open_room_skipped
/// LAW: fold_only_unread_is_open_room
/// LAW: fold_last_unread_next
/// LAW: fold_first_eligible_wins
/// LAW: fold_simultaneous_arrivals_ordered
/// LAW: fold_no_next_during_search
pub fn fold_next_unread(
    rows: &[FoldRowFacts],
    open: Option<FoldRoomKey>,
) -> Option<FoldRoomKey> {
    rows.iter()
        .filter(|row| {
            row.unread > 0
                && !row.muted
                && !row.archived
                && open.as_ref().is_none_or(|key| !fold_room_key_eq(&row.key, key))
        })
        .map(|row| row.key.clone())
        .next()
}

/// LAW: fold_next_activation_matches
/// LAW: fold_next_activation_stale
/// LAW: fold_next_activation_vanished
/// LAW: fold_next_activation_ineligible
/// LAW: fold_next_activation_search_bound
pub fn fold_next_activation(
    bound: Option<&FoldRoomKey>,
    live: Option<&FoldRowFacts>,
) -> Option<FoldRoomKey> {
    let (bound, live) = match (bound, live) {
        (Some(bound), Some(live))
            if fold_room_key_eq(bound, &live.key)
                && live.unread > 0
                && !live.muted
                && !live.archived =>
        {
            (bound, live)
        }
        _ => return None,
    };
    let _ = live;
    Some(bound.clone())
}

/// LAW: fold_restore_empty
/// LAW: fold_restore_keeps_room
pub fn fold_restore_target(anchor_index: Option<usize>, count: usize) -> Option<usize> {
    if count == 0 {
        return None;
    }
    Some(match anchor_index {
        Some(index) if index < count => index,
        Some(index) => index.min(count - 1),
        None => 0,
    })
}

/// LAW: fold_open_clears_opened
/// LAW: fold_open_leaves_other
/// LAW: fold_preview_never_clears
pub fn fold_open_clears_only(open: Option<&FoldRoomKey>, row: &FoldRoomKey, unread: u32) -> u32 {
    match open {
        Some(key) if fold_room_key_eq(key, row) => 0,
        _ => unread,
    }
}

/// Item 18: `true` when a row shows under the Unread filter segment.
/// LAW: fold_unread_keeps_unread_room
/// LAW: fold_unread_drops_read_room
/// LAW: fold_unread_drops_muted_room
/// LAW: fold_unread_drops_archived_room
/// LAW: fold_all_keeps_every_room
/// LAW: fold_filter_keeps_order
pub fn fold_unread_visible(count: u32, muted: bool, archived: bool, unread_only: bool) -> bool {
    if unread_only {
        count > 0 && !muted && !archived
    } else {
        true
    }
}

/// Item 18: what the next Escape does. First from Expanded returns to the
/// query, then clears it, then folds; idle does nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldEscape {
    ReturnQuery,
    ClearQuery,
    Fold,
    None,
}

/// LAW: fold_escape_first_returns_query
/// LAW: fold_escape_second_clears
/// LAW: fold_escape_third_folds
/// LAW: fold_escape_idle_none
pub fn fold_escape_step(expanded: bool, has_query: bool) -> FoldEscape {
    match (expanded, has_query) {
        (true, true) => FoldEscape::ReturnQuery,
        (false, true) => FoldEscape::ClearQuery,
        (true, false) => FoldEscape::Fold,
        (false, false) => FoldEscape::None,
    }
}
