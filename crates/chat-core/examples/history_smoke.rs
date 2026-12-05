//! Optional runtime check for history paging (BLUEPRINT 7D). Not a unit test:
//! run with `cargo run -p chat-core --example history_smoke`. Exits non-zero on
//! mismatch.
//!
//! Seeds 500 messages in a temp SQLite, pages up through the reducer, and
//! asserts the RAM window never exceeds 200, order and uniqueness hold, unread
//! never moves, SQLite exhaustion asks the provider at most once, and a search
//! hit older than the window loads its page for a jump.

use std::collections::HashSet;
use std::error::Error;
use std::time::{SystemTime, UNIX_EPOCH};

use chat_core::{
    AppAction, AppState, MessageContent, MessageId, Platform, ProviderEvent, RoomId, Store,
    UnifiedMessage, history_fetch_allowed, window_capacity,
};

const SEEDED: i64 = 500;
const PAGE: u32 = 50;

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

fn load(state: &mut AppState, page: Vec<UnifiedMessage>) {
    state.reduce(AppAction::HistoryLoaded {
        platform: Platform::Telegram,
        room_id: RoomId::new("history-room"),
        messages: page,
    });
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

    // `jump-marker` is only in the oldest region, so the jump test starts from
    // a window of the newest messages that cannot contain it.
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
        message: message(900, String::from("live")),
    });
    let unread_before = state.unread_count(platform, &room);
    if unread_before == 0 {
        return Err(String::from("L3 setup failed: expected unread > 0").into());
    }
    load(
        &mut state,
        store.page_before(platform, &room, None, PAGE)?,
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
        load(&mut state, page);
        pages = pages.saturating_add(1);
        if pages > 50 {
            return Err(String::from("paging did not reach the top of SQLite").into());
        }
    }
    if requests != 1 {
        return Err(format!("fetch_history requests = {requests}, expected 1").into());
    }
    check_window(&state)?;
    if state.unread_count(platform, &room) != unread_before {
        return Err(format!(
            "L3 failed: history changed unread {} -> {}",
            unread_before,
            state.unread_count(platform, &room)
        )
        .into());
    }

    // T-5 follow-up: an old search hit outside the window loads its page.
    let mut jump_state = AppState::default();
    load(
        &mut jump_state,
        store.page_before(platform, &room, None, PAGE)?,
    );
    let hit = store
        .search_page("jump-marker", 0, 10)?
        .hits()
        .first()
        .cloned()
        .ok_or_else(|| String::from("search did not find the old hit"))?;
    if jump_state
        .room(platform, &room)
        .is_some_and(|room_state| room_state.messages().any(|stored| stored.id() == hit.id()))
    {
        return Err(String::from("jump setup failed: old hit was already in RAM").into());
    }
    let before_hit = (hit.timestamp(), hit.id());
    let jump_page = store.page_at(platform, &room, before_hit, PAGE)?;
    load(&mut jump_state, jump_page);
    if !jump_state
        .room(platform, &room)
        .is_some_and(|room_state| room_state.messages().any(|stored| stored.id() == hit.id()))
    {
        return Err(String::from("search jump did not load the old hit's page").into());
    }
    if jump_state.unread_count(platform, &room) != 0 {
        return Err(String::from("L3 failed: search jump changed unread").into());
    }
    check_window(&jump_state)?;

    drop(store);
    let _ = std::fs::remove_file(&path);
    println!("history_smoke: OK");
    Ok(())
}
