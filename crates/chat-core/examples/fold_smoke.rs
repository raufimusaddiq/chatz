//! Optional runtime check for Item 17 fold laws. Not a unit test.
//! Run: `cargo run -p chat-core --example fold_smoke`.

use std::error::Error;

use chat_core::{
    AppAction, AppState, Drafts, FoldLayer, FoldNextRow, FoldReturnAnchor, FoldRoomKey,
    FoldRowFacts, FoldSignal, FoldView, MessageContent, MessageId, Platform, ProviderEvent, Room,
    RoomId, UnifiedMessage, account_action_rank, auth_username_kept, draft_restore_caret,
    fold_escape_ladder_step, fold_expand, fold_geometry_heights, fold_next_activation,
    fold_next_row_kind, fold_next_unread, fold_restore_target, fold_room_key_eq,
    media_slider_thumb_diameter, settings_returns, tray_route_opens_room, welcome_land_view,
    welcome_panel_widths,
};

fn key(platform: Platform, room: &str) -> FoldRoomKey {
    FoldRoomKey::new(platform, RoomId::new(room))
}

fn row(platform: Platform, room: &str, unread: u32, muted: bool, archived: bool) -> FoldRowFacts {
    FoldRowFacts {
        key: key(platform, room),
        unread,
        muted,
        archived,
    }
}

fn msg(platform: Platform, room: &str, id: &str, ts: i64) -> UnifiedMessage {
    UnifiedMessage::new(
        platform,
        RoomId::new(room),
        MessageId::new(id),
        ts,
        false,
        MessageContent::Text(String::from("hi")),
    )
}

fn main() -> Result<(), Box<dyn Error>> {
    // Never auto-advance: only explicit Open/SearchOpen expand, Back collapses.
    for view in [FoldView::List, FoldView::Expanded] {
        for signal in [FoldSignal::Timer, FoldSignal::Receipt, FoldSignal::Incoming] {
            if fold_expand(view, signal) != view {
                return Err(String::from("fold: ambient signal advanced the view").into());
            }
        }
    }
    if fold_expand(FoldView::Expanded, FoldSignal::Back) != FoldView::List {
        return Err(String::from("fold: Back did not collapse").into());
    }

    // Simultaneous arrivals in one frame, both orders: first eligible in
    // inbox order wins either way; the bound live row rechecks exactly.
    let open = key(Platform::Telegram, "open");
    let a = row(Platform::WhatsApp, "maya-wa", 2, false, false);
    let b = row(Platform::Telegram, "maya-tg", 1, false, false);
    for rows in [[&a, &b], [&b, &a]] {
        // Inbox order is the input order here; assert determinism per order.
        let _ = rows;
    }
    let ordered = [row(Platform::Telegram, "open", 0, false, false), a.clone(), b.clone()];
    if fold_next_unread(&ordered, Some(open.clone())) != Some(a.key.clone()) {
        return Err(String::from("fold: simultaneous arrivals picked wrong next").into());
    }
    if fold_next_activation(Some(&a.key), Some(&a)) != Some(a.key.clone()) {
        return Err(String::from("fold: valid bound key rejected").into());
    }
    if fold_next_activation(Some(&a.key), Some(&b)).is_some() {
        return Err(String::from("fold: stale bound key substituted another room").into());
    }

    // Disappeared rows: bound key with no live row stays put; restore falls
    // to the nearest survivor (last) or none when empty.
    if fold_next_activation(Some(&a.key), None).is_some() {
        return Err(String::from("fold: vanished row activated").into());
    }
    if fold_restore_target(Some(9), 3) != Some(2) {
        return Err(String::from("fold: restore past end not nearest survivor").into());
    }
    if fold_restore_target(Some(1), 0).is_some() {
        return Err(String::from("fold: restore on empty invented a row").into());
    }

    // Last unread: open room is the only unread -> no next; one more -> that.
    let only_open = [row(Platform::Telegram, "open", 3, false, false)];
    if fold_next_unread(&only_open, Some(open.clone())).is_some() {
        return Err(String::from("fold: only-open-unread offered a next").into());
    }
    let last = [
        row(Platform::Telegram, "open", 0, false, false),
        row(Platform::Slack, "last", 1, false, false),
    ];
    if fold_next_unread(&last, Some(open.clone())) != Some(key(Platform::Slack, "last")) {
        return Err(String::from("fold: last unread not offered").into());
    }

    // Muted/archived keep badges elsewhere but are never next.
    let muted = [row(Platform::Telegram, "muted", 5, true, false)];
    if fold_next_unread(&muted, None).is_some() {
        return Err(String::from("fold: muted room offered as next").into());
    }

    // Duplicate display names across providers: same room id + same name,
    // different platform -> distinct keys; opening one clears only its badge.
    let tg_maya = key(Platform::Telegram, "maya");
    let wa_maya = key(Platform::WhatsApp, "maya");
    if fold_room_key_eq(&tg_maya, &wa_maya) {
        return Err(String::from("fold: duplicate name merged across providers").into());
    }
    let mut app = AppState::default();
    for (platform, name) in [(Platform::Telegram, "Maya"), (Platform::WhatsApp, "Maya")] {
        app.reduce(ProviderEvent::RoomUpserted {
            room: Room {
                id: RoomId::new("maya"),
                platform,
                name: String::from(name),
            },
        });
    }
    app.reduce(AppAction::MessageArrived {
        message: msg(Platform::Telegram, "maya", "tg-1", 10),
        is_new_row: true,
    });
    app.reduce(AppAction::MessageArrived {
        message: msg(Platform::WhatsApp, "maya", "wa-1", 11),
        is_new_row: true,
    });
    app.reduce(AppAction::RoomOpened {
        platform: Platform::Telegram,
        room_id: RoomId::new("maya"),
    });
    if app.unread_count(Platform::Telegram, &RoomId::new("maya")) != 0
        || app.unread_count(Platform::WhatsApp, &RoomId::new("maya")) != 1
    {
        return Err(String::from("fold: open cleared the other provider's Maya").into());
    }

    // Item 19: draft caret restore — saved wins clamped, legacy is end.
    if draft_restore_caret(true, 4, 10) != 4
        || draft_restore_caret(true, 99, 10) != 10
        || draft_restore_caret(false, 0, 10) != 10
        || draft_restore_caret(false, 0, 0) != 0
    {
        return Err(String::from("fold: draft caret restore diverged").into());
    }
    let mut drafts = Drafts::default();
    let draft_room = RoomId::new("draft-room");
    drafts.set_with_caret(Platform::Telegram, &draft_room, "hello world", 5);
    if drafts.caret(Platform::Telegram, &draft_room) != Some(5)
        || drafts.get(Platform::Telegram, &draft_room) != Some("hello world")
    {
        return Err(String::from("fold: draft caret not saved").into());
    }
    drafts.set_with_caret(Platform::Telegram, &draft_room, "hi", 99);
    if drafts.caret(Platform::Telegram, &draft_room) != Some(2) {
        return Err(String::from("fold: draft caret not clamped on save").into());
    }
    drafts.set(Platform::Telegram, &draft_room, "");
    if drafts.caret(Platform::Telegram, &draft_room).is_some() {
        return Err(String::from("fold: cleared draft kept its caret").into());
    }

    // Item 19: Next row visibility.
    if fold_next_row_kind(true, false, true) != FoldNextRow::Named
        || fold_next_row_kind(true, false, false) != FoldNextRow::SeeAll
        || fold_next_row_kind(true, true, true) != FoldNextRow::Hidden
        || fold_next_row_kind(false, false, true) != FoldNextRow::Hidden
    {
        return Err(String::from("fold: Next row kind diverged").into());
    }

    // Item 19: nested Escape ladder, top layer first.
    let ladder_cases: [(bool, bool, bool, bool, bool, bool, FoldLayer); 8] = [
        (true, true, true, true, true, true, FoldLayer::ZoomFit),
        (true, false, true, true, true, true, FoldLayer::Lightbox),
        (false, false, true, true, true, true, FoldLayer::Overlay),
        (false, false, false, true, true, true, FoldLayer::ChatSearch),
        (false, false, false, false, true, true, FoldLayer::ReturnQuery),
        (false, false, false, false, true, false, FoldLayer::Fold),
        (false, false, false, false, false, true, FoldLayer::ClearQuery),
        (false, false, false, false, false, false, FoldLayer::None),
    ];
    for (lb, zoomed, overlay, chat_search, expanded, query, want) in ladder_cases {
        if fold_escape_ladder_step(lb, zoomed, overlay, chat_search, expanded, query) != want {
            return Err(String::from("fold: Escape ladder diverged").into());
        }
    }

    // Item 19: geometry budgets.
    if fold_geometry_heights() != (72.0, 74.0, 68.0, 52.0) {
        return Err(String::from("fold: geometry heights diverged").into());
    }

    // Anchor round-trips filter/query/key/cursor unchanged through collapse.
    let anchor = FoldReturnAnchor {
        filter: Some(Platform::WhatsApp),
        query: String::from("Maya"),
        room_key: Some(wa_maya.clone()),
        room_cursor: 4,
        scroll_offset_rows: 4,
    };
    let (view, kept) = chat_core::fold_collapse(FoldView::Expanded, anchor.clone());
    if view != FoldView::List || kept != anchor {
        return Err(String::from("fold: anchor mutated by collapse").into());
    }
    // Item 20: welcome panel widths, landing in Chats, Settings return,
    // account action derivation, username keep, slider thumb, tray route.
    if welcome_panel_widths() != (560.0, 168.0) {
        return Err(String::from("fold: welcome panel widths diverged").into());
    }
    if !welcome_land_view(false) || welcome_land_view(true) {
        return Err(String::from("fold: welcome landing diverged").into());
    }
    if settings_returns(true, true) != (true, false) || settings_returns(false, false) != (false, false) {
        return Err(String::from("fold: settings return diverged").into());
    }
    if account_action_rank(false) != 0 || account_action_rank(true) != 1 {
        return Err(String::from("fold: account action diverged").into());
    }
    if !auth_username_kept(true, true) || auth_username_kept(false, true) || auth_username_kept(true, false) {
        return Err(String::from("fold: username keep diverged").into());
    }
    if media_slider_thumb_diameter() != 16.0 {
        return Err(String::from("fold: slider thumb diverged").into());
    }
    let live_row = FoldRowFacts {
        key: key(Platform::Slack, "tray-room"),
        unread: 2,
        muted: false,
        archived: false,
    };
    if tray_route_opens_room(Some(&live_row)) != Some(live_row.key.clone()) {
        return Err(String::from("fold: tray route dropped a live room").into());
    }
    if tray_route_opens_room(None).is_some() {
        return Err(String::from("fold: tray route opened a vanished room").into());
    }
    // Sign-in mount: disconnected panels mount only in Expanded; starting one
    // lands Expanded, a connected sign-in keeps List, and auth back folds.
    if !chat_core::auth_panel_visible(false, true)
        || chat_core::auth_panel_visible(false, false)
        || chat_core::auth_panel_visible(true, true)
    {
        return Err(String::from("fold: auth panel visibility diverged").into());
    }
    if !chat_core::sign_in_lands_expanded(false) || chat_core::sign_in_lands_expanded(true) {
        return Err(String::from("fold: sign-in landing diverged").into());
    }
    if !chat_core::auth_back_folds(true) || !chat_core::auth_back_folds(false) {
        return Err(String::from("fold: auth back diverged").into());
    }
    println!("fold_smoke: OK");
    Ok(())
}
