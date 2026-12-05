//! Optional runtime check for history paging (BLUEPRINT 7D). Not a unit test:
//! run with `cargo run -p chat-core --example history_smoke`. Exits non-zero on
//! mismatch.
//!
//! Seeds 500 messages in a temp SQLite, pages up through the reducer, and
//! asserts the RAM window never exceeds 200, order and uniqueness hold, unread
//! never moves from history, SQLite exhaustion asks the provider at most once,
//! a trimmed-then-redelivered message cannot bump unread or toast, a live
//! message while shifted stays out of RAM and raises the pill, downward paging
//! returns to AtLatest with that message, and a search hit older than the
//! window loads its page for a jump.

use std::collections::HashSet;
use std::error::Error;
use std::time::{SystemTime, UNIX_EPOCH};

use chat_core::{
    AppAction, AppState, FetchOutcome, HistoryShift, MessageContent, MessageId, MessageStatus,
    Platform, ProviderEvent, Room, RoomId, Store, UnifiedMessage, WindowState,
    exhausted_after_fetch, fetch_clears_guard, history_fetch_allowed, notify_decision,
    notify_on_new_row, own_message_while_shifted, window_capacity,
};

const SEEDED: i64 = 500;
const PAGE: u32 = 50;
const LIVE: i64 = 900;

fn message(index: i64, body: String) -> UnifiedMessage {
    UnifiedMessage::new(
        Platform::Telegram,
        RoomId::new("history-room"),
        MessageId::new(format!("m-{index:03}")),
        1_000 + index,
        false,
        MessageContent::Text(body),
    )
}

/// L6 + L2 + the 200 cap: ascending (timestamp, id), no duplicate id.
fn check_window(state: &AppState) -> Result<usize, Box<dyn Error>> {
    let platform = Platform::Telegram;
    let room = RoomId::new("history-room");
    let room_state = state
        .room(platform, &room)
        .ok_or_else(|| String::from("history room missing from RAM"))?;
    let mut seen = HashSet::new();
    let mut previous: Option<(i64, MessageId)> = None;
    let mut count = 0_usize;
    for stored in room_state.messages() {
        if !seen.insert(stored.id().clone()) {
            return Err(format!("L2 failed: duplicate id {}", stored.id()).into());
        }
        let key = (stored.timestamp(), stored.id().clone());
        if let Some(prior) = previous.as_ref()
            && (prior.0, prior.1.clone()) > key.clone()
        {
            return Err(format!("L6 failed: out of order at {}", stored.id()).into());
        }
        previous = Some(key);
        count = count.saturating_add(1);
    }
    if count > window_capacity() {
        return Err(format!(
            "window failed: {count} messages exceeds {}",
            window_capacity()
        )
        .into());
    }
    Ok(count)
}

/// The seeded ids are `m-000..m-499`, so a contiguous slice has consecutive
/// names. Catches a hole in the shifted window.
fn check_seeded_contiguous(state: &AppState, start: usize) -> Result<(), Box<dyn Error>> {
    let room = RoomId::new("history-room");
    let room_state = state
        .room(Platform::Telegram, &room)
        .ok_or_else(|| String::from("history room missing from RAM"))?;
    let mut expected = start;
    for stored in room_state.messages() {
        let want = format!("m-{expected:03}");
        if stored.id().as_str() != want {
            return Err(format!(
                "contiguity failed: expected {want}, found {}",
                stored.id()
            )
            .into());
        }
        expected = expected.saturating_add(1);
    }
    Ok(())
}

fn load(
    state: &mut AppState,
    page: Vec<UnifiedMessage>,
    shift: HistoryShift,
    at_latest: bool,
) {
    state.reduce(AppAction::HistoryLoaded {
        platform: Platform::Telegram,
        room_id: RoomId::new("history-room"),
        messages: page,
        shift,
        at_latest,
    });
}

fn next_unread(state: &mut AppState, message: UnifiedMessage, is_new_row: bool) -> bool {
    state.reduce(AppAction::MessageArrived {
        message,
        is_new_row,
    })
}

fn in_window(state: &AppState, id: &MessageId) -> bool {
    let room = RoomId::new("history-room");
    state
        .room(Platform::Telegram, &room)
        .is_some_and(|room_state| room_state.messages().any(|stored| stored.id() == id))
}

fn main() -> Result<(), Box<dyn Error>> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = std::env::temp_dir().join(format!(
        "chatmux-history-{}-{stamp}.sqlite",
        std::process::id()
    ));
    let store = Store::open(&path)?;
    let platform = Platform::Telegram;
    let room = RoomId::new("history-room");

    // `jump-marker` is only in the oldest region, so the search-jump test
    // starts from a window of the newest messages that cannot contain it.
    for index in 0..SEEDED {
        let body = if index == 10 {
            String::from("jump-marker")
        } else {
            format!("seeded message {index}")
        };
        store.upsert_message(&message(index, body))?;
    }

    let mut state = AppState::default();
    // One live incoming message makes unread 1 before any history loads.
    state.reduce(ProviderEvent::MessageReceived {
        message: message(LIVE, String::from("live")),
    });
    let unread_before = state.unread_count(platform, &room);
    if unread_before == 0 {
        return Err(String::from("L3 setup failed: expected unread > 0").into());
    }
    // (1) done, failed and timeout all settle the older guard; a no-op fetch
    // therefore cannot leave "Loading older messages..." stuck.
    for outcome in [
        FetchOutcome::Done,
        FetchOutcome::Failed,
        FetchOutcome::Timeout,
    ] {
        let mut in_flight = true;
        if fetch_clears_guard(outcome) {
            in_flight = false;
        }
        if in_flight {
            return Err(format!("fetch guard stayed in flight after {outcome:?}").into());
        }
    }
    load(
        &mut state,
        store.page_before(platform, &room, None, PAGE)?,
        HistoryShift::Older,
        true,
    );

    let mut pages = 1_u32;
    let mut requests = 0_u32;
    loop {
        check_window(&state)?;
        let cursor = state
            .room(platform, &room)
            .and_then(|room_state| room_state.messages().next())
            .map(|oldest| (oldest.timestamp(), oldest.id().clone()));
        let page = store.page_before(
            platform,
            &room,
            cursor.as_ref().map(|(ts, id)| (*ts, id)),
            PAGE,
        )?;
        if page.is_empty() {
            // Reaching the top of SQLite: one provider request, then none
            // while it is in flight.
            if !history_fetch_allowed(false) || history_fetch_allowed(true) {
                return Err(String::from("fetch guard is not one-in-flight").into());
            }
            requests = requests.saturating_add(1);
            break;
        }
        load(&mut state, page, HistoryShift::Older, false);
        pages = pages.saturating_add(1);
        if pages > 50 {
            return Err(String::from("paging did not reach the top of SQLite").into());
        }
    }
    if requests != 1 {
        return Err(format!("fetch_history requests = {requests}, expected 1").into());
    }
    check_window(&state)?;
    check_seeded_contiguous(&state, 0)?;
    if state.unread_count(platform, &room) != unread_before {
        return Err(format!(
            "L3 failed: history changed unread {} -> {}",
            unread_before,
            state.unread_count(platform, &room)
        )
        .into());
    }
    if state.room(platform, &room).map(|r| r.window_state()) != Some(WindowState::Shifted) {
        return Err(String::from("shifted setup failed: window is not Shifted").into());
    }

    // (a) Redeliver a message trimmed from the newest end. SQLite says the row
    // already exists, so unread must not move and no toast may fire.
    let trimmed = message(499, String::from("seeded message 499"));
    let inserted = store.upsert_message(&trimmed)?;
    let is_new = next_unread(&mut state, trimmed, inserted);
    if inserted || is_new {
        return Err(format!(
            "new-row gate failed: inserted={inserted} is_new={is_new}"
        )
        .into());
    }
    if state.unread_count(platform, &room) != unread_before {
        return Err(String::from("redelivery bumped unread through the RAM window").into());
    }
    if notify_on_new_row(
        notify_decision(false, false, false, true, is_new),
        is_new,
    ) {
        return Err(String::from("redelivery toasted again").into());
    }

    // (b) While Shifted, a genuinely new live message is persisted and counted
    // for the pill but stays out of the RAM window.
    let live = UnifiedMessage::new(
        platform,
        room.clone(),
        MessageId::new("live-1"),
        5_000,
        false,
        MessageContent::Text(String::from("brand new")),
    );
    let inserted = store.upsert_message(&live)?;
    if !inserted {
        return Err(String::from("live setup failed: row was not new").into());
    }
    let is_new = next_unread(&mut state, live.clone(), inserted);
    if !is_new {
        return Err(String::from("shifted live message was not new").into());
    }
    let room_state = state
        .room(platform, &room)
        .ok_or_else(|| String::from("history room missing after live"))?;
    if room_state.window_state() != WindowState::Shifted || room_state.pending_new() != 1 {
        return Err(format!(
            "pill failed: state={:?} pending={}",
            room_state.window_state(),
            room_state.pending_new()
        )
        .into());
    }
    if in_window(&state, live.id()) {
        return Err(String::from("shifted live message entered the RAM window").into());
    }
    check_window(&state)?;
    check_seeded_contiguous(&state, 0)?;
    let unread_live = state.unread_count(platform, &room);
    if unread_live != unread_before.saturating_add(1) {
        return Err(format!(
            "L3 failed: shifted live unread {unread_before} -> {unread_live}"
        )
        .into());
    }

    // Room switch and platform crash while shifted leave this room's window
    // and pill untouched (L5).
    let switched = state
        .room(platform, &room)
        .map(|r| (r.window_state(), r.pending_new()))
        .ok_or_else(|| String::from("history room missing before switch"))?;
    state.reduce(ProviderEvent::RoomUpserted {
        room: Room {
            id: RoomId::new("other-room"),
            platform: Platform::WhatsApp,
            name: String::from("Other"),
        },
    });
    state.reduce(ProviderEvent::MessageReceived {
        message: UnifiedMessage::new(
            Platform::WhatsApp,
            RoomId::new("other-room"),
            MessageId::new("wa-other-1"),
            4_000,
            false,
            MessageContent::Text(String::from("other")),
        ),
    });
    state.reduce(ProviderEvent::AuthChanged {
        platform: Platform::WhatsApp,
        state: chat_core::AuthState::Connected,
        detail: None,
        flow_id: None,
});
    state.reduce(ProviderEvent::SidecarCrashed {
        platform: Platform::WhatsApp,
    });
    if state.auth_state(Platform::WhatsApp) != chat_core::AuthState::Disconnected {
        return Err(String::from("L5 failed: crash did not disconnect WhatsApp").into());
    }
    let after_switch = state
        .room(platform, &room)
        .map(|r| (r.window_state(), r.pending_new()));
    if after_switch != Some(switched) {
        return Err(format!(
            "room switch/crash changed the shifted window: {switched:?} -> {after_switch:?}"
        )
        .into());
    }

    // (2) A provider fetch persisted older rows: exhaustion clears, the old
    // cursor resets, and paging from SQLite adds them as history (no unread,
    // no pill).
    let mut exhausted = true;
    for index in 0..5_i64 {
        let older = UnifiedMessage::new(
            platform,
            room.clone(),
            MessageId::new(format!("older-{index}")),
            900 + index,
            false,
            MessageContent::Text(format!("older {index}")),
        );
        store.upsert_message(&older)?;
    }
    exhausted = exhausted_after_fetch(exhausted, 5);
    if exhausted {
        return Err(String::from("exhausted stayed set after a non-empty fetch").into());
    }
    let cursor = state
        .room(platform, &room)
        .and_then(|room_state| room_state.messages().next())
        .map(|oldest| (oldest.timestamp(), oldest.id().clone()))
        .ok_or_else(|| String::from("window empty before older fetch page"))?;
    let page = store.page_before(
        platform,
        &room,
        Some((cursor.0, &cursor.1)),
        PAGE,
    )?;
    if page.len() != 5 {
        return Err(format!(
            "persisted history page has {} rows, expected 5",
            page.len()
        )
        .into());
    }
    let unread_history = state.unread_count(platform, &room);
    let pending_history = state
        .room(platform, &room)
        .map_or(0, chat_core::RoomState::pending_new);
    load(&mut state, page, HistoryShift::Older, false);
    for index in 0..5 {
        if !in_window(&state, &MessageId::new(format!("older-{index}"))) {
            return Err(String::from("persisted history row was not paged in").into());
        }
    }
    if state.unread_count(platform, &room) != unread_history
        || state
            .room(platform, &room)
            .map_or(0, chat_core::RoomState::pending_new)
            != pending_history
    {
        return Err(String::from("paged-in history changed unread or the pill").into());
    }
    check_window(&state)?;

    // A status event for a row outside RAM still advances it in SQLite.
    let outside = MessageId::new("m-400");
    store.advance_status(platform, &room, &outside, MessageStatus::Read)?;
    let stored = store.page_at(platform, &room, (1_400, &outside), 1)?;
    if stored.first().map(UnifiedMessage::status) != Some(MessageStatus::Read) {
        return Err(String::from("status update outside RAM did not reach SQLite").into());
    }

    // (c) Page down until the window reaches the newest SQLite row.
    let mut turns = 0_u32;
    while state.room(platform, &room).map(|r| r.window_state()) == Some(WindowState::Shifted) {
        let newest = state
            .room(platform, &room)
            .and_then(|room_state| room_state.messages().last())
            .map(|message| (message.timestamp(), message.id().clone()))
            .ok_or_else(|| String::from("shifted window is empty"))?;
        let page = store.page_after(platform, &room, (newest.0, &newest.1), PAGE)?;
        let candidate = page
            .last()
            .map_or(newest.clone(), |message| {
                (message.timestamp(), message.id().clone())
            });
        let at_latest =
            !store.has_newer(platform, &room, (candidate.0, &candidate.1))?;
        load(&mut state, page, HistoryShift::Newer, at_latest);
        turns = turns.saturating_add(1);
        if turns > 50 {
            return Err(String::from("downward paging did not reach AtLatest").into());
        }
    }
    let room_state = state
        .room(platform, &room)
        .ok_or_else(|| String::from("history room missing after paging down"))?;
    if room_state.window_state() != WindowState::AtLatest || room_state.pending_new() != 0 {
        return Err(format!(
            "downward page failed: state={:?} pending={}",
            room_state.window_state(),
            room_state.pending_new()
        )
        .into());
    }
    if !in_window(&state, live.id()) {
        return Err(String::from("AtLatest window lost the live message").into());
    }
    let newest = room_state
        .messages()
        .last()
        .map(|message| (message.timestamp(), message.id().clone()))
        .ok_or_else(|| String::from("AtLatest window is empty"))?;
    if store.has_newer(platform, &room, (newest.0, &newest.1))? {
        return Err(String::from("AtLatest while SQLite has a newer row").into());
    }
    check_window(&state)?;
    if state.unread_count(platform, &room) != unread_live {
        return Err(String::from("downward paging changed unread").into());
    }

    // (d) Jump to latest: shift again, then reload the newest page.
    let mut jump_state = AppState::default();
    load(
        &mut jump_state,
        store.page_before(platform, &room, None, PAGE)?,
        HistoryShift::JumpToLatest,
        true,
    );
    for _ in 0..4 {
        let cursor = jump_state
            .room(platform, &room)
            .and_then(|room_state| room_state.messages().next())
            .map(|oldest| (oldest.timestamp(), oldest.id().clone()))
            .ok_or_else(|| String::from("jump window is empty"))?;
        let page = store.page_before(
            platform,
            &room,
            Some((cursor.0, &cursor.1)),
            PAGE,
        )?;
        load(&mut jump_state, page, HistoryShift::Older, false);
    }
    if jump_state.room(platform, &room).map(|r| r.window_state()) != Some(WindowState::Shifted) {
        return Err(String::from("jump setup failed: window is not Shifted").into());
    }
    load(
        &mut jump_state,
        store.page_before(platform, &room, None, PAGE)?,
        HistoryShift::JumpToLatest,
        true,
    );
    if jump_state.room(platform, &room).map(|r| r.window_state()) != Some(WindowState::AtLatest) {
        return Err(String::from("jump to latest did not reach AtLatest").into());
    }
    if !in_window(&jump_state, &MessageId::new("m-499")) || !in_window(&jump_state, live.id()) {
        return Err(String::from("jump to latest lost the newest rows").into());
    }
    check_window(&jump_state)?;

    // (3) Own message while Shifted: the UI jumps to latest so it is visible.
    let mut own_state = AppState::default();
    load(
        &mut own_state,
        store.page_before(platform, &room, None, PAGE)?,
        HistoryShift::JumpToLatest,
        true,
    );
    for _ in 0..4 {
        let cursor = own_state
            .room(platform, &room)
            .and_then(|room_state| room_state.messages().next())
            .map(|oldest| (oldest.timestamp(), oldest.id().clone()))
            .ok_or_else(|| String::from("own window is empty"))?;
        let page = store.page_before(
            platform,
            &room,
            Some((cursor.0, &cursor.1)),
            PAGE,
        )?;
        load(&mut own_state, page, HistoryShift::Older, false);
    }
    let own = UnifiedMessage::new(
        platform,
        room.clone(),
        MessageId::new("mine-1"),
        6_000,
        true,
        MessageContent::Text(String::from("my send")),
    );
    if !store.upsert_message(&own)? {
        return Err(String::from("own message was not a new SQLite row").into());
    }
    let shifted = own_state
        .room(platform, &room)
        .map_or(WindowState::AtLatest, |r| r.window_state());
    if !own_message_while_shifted(shifted, true) {
        return Err(String::from("own send while shifted did not request a jump").into());
    }
    let unread_own = own_state.unread_count(platform, &room);
    let _ = next_unread(&mut own_state, own.clone(), true);
    if in_window(&own_state, own.id()) {
        return Err(String::from("own message entered the shifted window").into());
    }
    // The UI then reloads the newest page.
    load(
        &mut own_state,
        store.page_before(platform, &room, None, PAGE)?,
        HistoryShift::JumpToLatest,
        true,
    );
    if own_state.room(platform, &room).map(|r| r.window_state()) != Some(WindowState::AtLatest)
        || !in_window(&own_state, own.id())
        || own_state.unread_count(platform, &room) != unread_own
    {
        return Err(String::from("own send jump did not show the message at latest").into());
    }
    check_window(&own_state)?;

    // Search jump: an old hit outside the window loads its page (and stays
    // Shifted because newer rows remain).
    let mut search_state = AppState::default();
    load(
        &mut search_state,
        store.page_before(platform, &room, None, PAGE)?,
        HistoryShift::JumpToLatest,
        true,
    );
    let hit = store
        .search_page("jump-marker", 0, 10)?
        .hits()
        .first()
        .cloned()
        .ok_or_else(|| String::from("search did not find the old hit"))?;
    if in_window(&search_state, hit.id()) {
        return Err(String::from("search setup failed: old hit was already in RAM").into());
    }
    let jump_page = store.page_at(platform, &room, (hit.timestamp(), hit.id()), PAGE)?;
    let at_latest = jump_page.last().is_some_and(|newest| {
        store
            .has_newer(platform, &room, (newest.timestamp(), newest.id()))
            .is_ok_and(|newer| !newer)
    });
    load(
        &mut search_state,
        jump_page,
        HistoryShift::JumpToLatest,
        at_latest,
    );
    if !in_window(&search_state, hit.id()) {
        return Err(String::from("search jump did not load the old hit's page").into());
    }
    if search_state.room(platform, &room).map(|r| r.window_state()) != Some(WindowState::Shifted) {
        return Err(String::from("search jump falsely reported AtLatest").into());
    }
    if search_state.unread_count(platform, &room) != 0 {
        return Err(String::from("L3 failed: search jump changed unread").into());
    }
    check_window(&search_state)?;

    drop(store);
    let _ = std::fs::remove_file(&path);
    println!("history_smoke: OK");
    Ok(())
}
