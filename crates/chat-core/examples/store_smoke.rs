//! Optional runtime check for the SQLite layer. Not a unit test: run with
//! `cargo run -p chat-core --example store_smoke`. Exits non-zero on mismatch.
//!
//! The compile-time gate cannot execute SQL, so this exercises the schema,
//! the L1 status guard, L2 upsert, FTS5 and windowed paging for real.

use std::error::Error;

use chat_core::{
    AppAction, AppState, MessageContent, MessageId, MessageStatus, Platform, ProviderEvent, Room,
    RoomId, Store, UnifiedMessage,
};

fn message(
    platform: Platform,
    room: &RoomId,
    id: &MessageId,
    timestamp: i64,
    body: &str,
) -> UnifiedMessage {
    UnifiedMessage::new(
        platform,
        room.clone(),
        id.clone(),
        timestamp,
        false,
        MessageContent::Text(body.to_string()),
    )
}

fn main() -> Result<(), Box<dyn Error>> {
    let store = Store::open_in_memory()?;
    let platform = Platform::Telegram;
    let room = RoomId::new("room-1");
    let id = MessageId::new("m-1");

    // L2: the same message twice leaves exactly one row.
    let first = message(platform, &room, &id, 10, "hello needle");
    store.upsert_message(&first)?;
    store.upsert_message(&first)?;
    let count = store.message_count(platform, &room)?;
    if count != 1 {
        return Err(
            format!("L2 failed: expected 1 row after duplicate upsert, got {count}").into(),
        );
    }

    // Drive the stored status to Read through the legal transition.
    let mut read = message(platform, &room, &id, 10, "hello needle");
    read.advance_status(MessageStatus::Read);
    store.upsert_message(&read)?;

    // L1 in SQLite: Read -> Delivered and Read -> Failed must both stay Read.
    let mut delivered = message(platform, &room, &id, 10, "hello needle");
    delivered.advance_status(MessageStatus::Delivered);
    store.upsert_message(&delivered)?;

    let mut failed = message(platform, &room, &id, 10, "hello needle");
    failed.advance_status(MessageStatus::Failed);
    store.upsert_message(&failed)?;

    let page = store.page_before(platform, &room, None, 10)?;
    let stored = page
        .first()
        .ok_or_else(|| String::from("page query returned no messages"))?;
    if stored.status() != MessageStatus::Read {
        return Err(format!(
            "L1 failed: stored status is {:?}, expected Read",
            stored.status()
        )
        .into());
    }
    if page.len() != 1 {
        return Err(format!("L2 failed: expected 1 paged row, got {}", page.len()).into());
    }

    // FTS5 is actually enabled and searchable.
    let hits = store.search("needle", 10)?;
    if hits.is_empty() {
        return Err(String::from("FTS5 search returned no hits for 'needle'").into());
    }
    if hits.first().map(UnifiedMessage::id) != Some(&id) {
        return Err(String::from("FTS5 search returned the wrong message").into());
    }

    // Windowed pagination before the newest key returns nothing older here.
    let older = store.page_before(platform, &room, Some((10, &id)), 10)?;
    if !older.is_empty() {
        return Err(format!("page_before returned {} unexpected rows", older.len()).into());
    }

    // RAM replay check: a duplicate MessageReceived must not roll Read back to
    // Sending (the id->ts index path used to replace the whole message).
    let mut state = AppState::default();
    state.reduce(ProviderEvent::MessageReceived {
        message: first.clone(),
    });
    state.reduce(ProviderEvent::MessageStatusUpdated {
        platform,
        room_id: room.clone(),
        message_id: id.clone(),
        status: MessageStatus::Read,
    });
    let unread_before = state.unread_count(platform, &room);
    state.reduce(ProviderEvent::MessageReceived {
        message: first.clone(),
    });
    let room_state = state
        .room(platform, &room)
        .ok_or_else(|| String::from("RAM reducer lost the room on replay"))?;
    let count = room_state.messages().count();
    if count != 1 {
        return Err(format!("L2 RAM failed: replayed message duplicated, got {count} rows").into());
    }
    let ram_status = room_state
        .messages()
        .find(|stored| stored.id() == &id)
        .map(UnifiedMessage::status)
        .ok_or_else(|| String::from("RAM reducer dropped the replayed message"))?;
    if ram_status != MessageStatus::Read {
        return Err(format!(
            "L1 RAM failed: replayed message status is {ram_status:?}, expected Read"
        )
        .into());
    }
    let unread_after = state.unread_count(platform, &room);
    if unread_after != unread_before {
        return Err(format!(
            "L3 RAM failed: replay changed unread {unread_before} -> {unread_after}"
        )
        .into());
    }

    // L3/L5: a room with unread > 0 is cleared by opening it, and the same
    // RoomId on another platform is untouched.
    let telegram_unread = state.unread_count(platform, &room);
    if telegram_unread == 0 {
        return Err(String::from("L3 setup failed: expected unread > 0 before open").into());
    }
    let other = Platform::WhatsApp;
    state.reduce(ProviderEvent::RoomUpserted {
        room: Room {
            id: room.clone(),
            platform: other,
            name: String::from("Same id, other platform"),
        },
    });
    state.reduce(ProviderEvent::MessageReceived {
        message: message(
            other,
            &room,
            &MessageId::new("wa-same-room"),
            20,
            "other network",
        ),
    });
    if state.unread_count(other, &room) == 0 {
        return Err(String::from("L5 setup failed: other platform room has no unread").into());
    }
    state.reduce(AppAction::RoomOpened {
        platform,
        room_id: room.clone(),
    });
    if state.unread_count(platform, &room) != 0 {
        return Err(format!(
            "L3 failed: opening the room left unread={}",
            state.unread_count(platform, &room)
        )
        .into());
    }
    if state.unread_count(other, &room) == 0 {
        return Err(String::from("L5 failed: opening a room cleared another platform's").into());
    }

    println!("store_smoke: OK");
    Ok(())
}
