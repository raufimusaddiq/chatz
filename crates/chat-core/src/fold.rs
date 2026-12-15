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

/// Item 19: where a restored draft's caret lands. A saved caret restores at
/// its byte offset clamped to the text; a legacy draft with no saved caret
/// lands at end-of-draft, never byte 0. Mirrors `draft_restore_caret`.
///
/// LAW: draft_caret_restores_saved
/// LAW: draft_caret_clamps_past_end
/// LAW: draft_caret_none_is_end
/// LAW: draft_caret_none_empty_is_zero
pub fn draft_restore_caret(has_caret: bool, saved: usize, len: usize) -> usize {
    if has_caret { saved.min(len) } else { len }
}

/// Item 19: which Next row renders beneath the composer. Named while an
/// eligible unread room exists, See all chats when none remains, hidden in
/// List and during search. Mirrors `fold_next_row_kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldNextRow {
    Named,
    SeeAll,
    Hidden,
}

/// LAW: fold_next_row_named_when_next
/// LAW: fold_next_row_see_all_when_empty
/// LAW: fold_next_row_hidden_during_search
/// LAW: fold_next_row_hidden_in_list
pub fn fold_next_row_kind(expanded: bool, searching: bool, has_next: bool) -> FoldNextRow {
    match (expanded, searching, has_next) {
        (true, false, true) => FoldNextRow::Named,
        (true, false, false) => FoldNextRow::SeeAll,
        _ => FoldNextRow::Hidden,
    }
}

/// Item 19: the nested Escape ladder, top layer first. Extends
/// `fold_escape_step` with the lightbox/overlay layers above the fold.
/// Mirrors `fold_escape_ladder_step`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldLayer {
    ZoomFit,
    Lightbox,
    Overlay,
    ChatSearch,
    Fold,
    ReturnQuery,
    ClearQuery,
    None,
}

/// LAW: fold_escape_zoom_fit_first
/// LAW: fold_escape_lightbox_close
/// LAW: fold_escape_overlay_third
/// LAW: fold_escape_chat_search_fourth
/// LAW: fold_escape_return_query_fifth
/// LAW: fold_escape_fold_sixth
/// LAW: fold_escape_clear_query_seventh
/// LAW: fold_escape_ladder_idle_none
pub fn fold_escape_ladder_step(
    lightbox_open: bool,
    zoomed: bool,
    overlay_open: bool,
    chat_search_open: bool,
    expanded: bool,
    has_query: bool,
) -> FoldLayer {
    if lightbox_open {
        if zoomed {
            FoldLayer::ZoomFit
        } else {
            FoldLayer::Lightbox
        }
    } else if overlay_open {
        FoldLayer::Overlay
    } else if chat_search_open {
        FoldLayer::ChatSearch
    } else {
        match (expanded, has_query) {
            (true, true) => FoldLayer::ReturnQuery,
            (true, false) => FoldLayer::Fold,
            (false, true) => FoldLayer::ClearQuery,
            (false, false) => FoldLayer::None,
        }
    }
}

/// LAW: fold_caption_above_zoom_bar
/// LAW: fold_identity_bar_72
/// LAW: fold_composer_74
/// LAW: fold_next_row_68
pub fn fold_geometry_heights() -> (f32, f32, f32, f32) {
    (72.0, 74.0, 68.0, 52.0)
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

/// Item 20: the welcome card cap (560pt) and the one uniform sign-in CTA
/// width, so the panel never jumps as labels change.
///
/// LAW: welcome_card_max_560
/// LAW: welcome_cta_uniform
pub fn welcome_panel_widths() -> (f32, f32) {
    (560.0, 168.0)
}

/// Item 20: connecting one account lands directly in Chats — the List view,
/// never Expanded, and never a second onboarding checklist.
///
/// LAW: welcome_lands_in_chats
/// LAW: welcome_never_lands_expanded
pub fn welcome_land_view(expanded: bool) -> bool {
    !expanded
}

/// Item 20: Settings Back and Escape both return to the previous Main
/// context (view, selection, unread untouched) and never open a room.
///
/// LAW: settings_back_returns
/// LAW: settings_esc_returns
/// LAW: settings_return_keeps_view
/// LAW: settings_return_never_opens
pub fn settings_returns(context_expanded: bool, _context_selected: bool) -> (bool, bool) {
    (context_expanded, false)
}

/// Item 20: account repair is derived from the slot, never stored twice.
/// Connected offers Sign out (1), disconnected offers Sign in (0). Mirrors
/// the Settings account rows and the open room's local reconnect affordance.
///
/// LAW: account_sign_in_when_disconnected
/// LAW: account_sign_out_when_connected
pub fn account_action_rank(connected: bool) -> u32 {
    u32::from(connected)
}

/// Item 20: the Meta username draft is not a secret. It is kept across an
/// auth-state change on the same platform and screen (the ig-error prefill),
/// and cleared only when the platform or screen changes. The password, code
/// and cookie drafts are always cleared.
///
/// LAW: auth_username_kept
/// LAW: auth_username_cleared
pub fn auth_username_kept(same_platform: bool, same_screen: bool) -> bool {
    same_platform && same_screen
}

/// Item 20: the media cache slider thumb diameter (a circle centred on the
/// fill edge).
///
/// LAW: media_slider_thumb_circle
pub fn media_slider_thumb_diameter() -> f32 {
    16.0
}

/// Item 20: tray activation and notification clicks open a room only when
/// the bound key still names a live row; a vanished key opens nothing and
/// substitutes nothing, exactly like the Next-Unread activation.
///
/// LAW: tray_route_opens
/// LAW: tray_route_no_room
pub fn tray_route_opens_room(live: Option<&FoldRowFacts>) -> Option<FoldRoomKey> {
    live.map(|row| row.key.clone())
}

/// Sign-in mount: the auth panel lives in Expanded (`chat_area`), so a
/// disconnected platform mounts it only there; starting its sign-in lands
/// Expanded, while a connected platform keeps List. Back/Esc from auth
/// folds to List and never opens a room. Mirrors `sign_in_mounts` /
/// `sign_in_lands` / `auth_back_view`.
///
/// LAW: sign_in_mounts_panel_when_disconnected_expanded
/// LAW: sign_in_hidden_when_disconnected_list
/// LAW: sign_in_hidden_when_connected_expanded
pub fn auth_panel_visible(connected: bool, expanded: bool) -> bool {
    !connected && expanded
}

/// LAW: sign_in_lands_expanded_when_disconnected
/// LAW: sign_in_lands_list_when_connected
pub fn sign_in_lands_expanded(connected: bool) -> bool {
    !connected
}

/// LAW: auth_back_folds_to_list
/// LAW: auth_back_stays_list
pub fn auth_back_folds(_expanded: bool) -> bool {
    true
}
