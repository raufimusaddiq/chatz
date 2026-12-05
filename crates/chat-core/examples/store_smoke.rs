//! Optional runtime check for the SQLite layer. Not a unit test: run with
//! `cargo run -p chat-core --example store_smoke`. Exits non-zero on mismatch.
//!
//! The compile-time gate cannot execute SQL, so this exercises the schema,
//! the L1 status guard, L2 upsert, FTS5 and windowed paging for real.

use std::error::Error;

use chat_core::{
    MessageContent, MessageId, MessageStatus, Platform, RoomId, Store, UnifiedMessage,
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

    println!("store_smoke: OK");
    Ok(())
}
