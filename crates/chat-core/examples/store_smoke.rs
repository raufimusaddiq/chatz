//! Optional runtime check for the SQLite layer. Not a unit test: run with
//! `cargo run -p chat-core --example store_smoke`. Exits non-zero on mismatch.
//!
//! The compile-time gate cannot execute SQL, so this exercises the schema,
//! the L1 status guard, L2 upsert, FTS5 and windowed paging for real.

use std::error::Error;

use chat_core::{
    AppAction, AppState, DEMO_ROOMS, EchoDecision, EchoHolds, INDIVIDUAL_TOASTS, MessageContent,
    MessageId, MessageStatus, Platform, ProviderEvent, Room, RoomId, SEARCH_PAGE_MAX, Store,
    TOAST_BUDGET, TOAST_PREVIEW_CHARS, UnifiedMessage, burst_individual, burst_summary,
    echo_matches_otid, is_live_message, local_id, local_send_message, notify_decision,
    search_next_offset,
    search_page_size, seed_purge_needed, should_notify, toast_preview, unread_total,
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

/// T-25: a Telegram group sender name is persisted, so it survives a process
/// restart and is loaded by both history pagers. Uses a real file on purpose.
fn restart_sender_name() -> Result<(), Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!("chatmux-t25-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("sender.sqlite");
    let _ = std::fs::remove_file(&path);
    let platform = Platform::Telegram;
    let room = RoomId::new("tg-group");
    let id = MessageId::new("tg-1");

    {
        let store = Store::open(&path)?;
        let mut message = message(platform, &room, &id, 42, "standup at 10");
        message.set_sender_name(Some(String::from("Grace Hopper")));
        store.upsert_message(&message)?;
    }

    let store = Store::open(&path)?;
    let before = store.page_before(platform, &room, None, 10)?;
    let reloaded = before
        .first()
        .ok_or_else(|| String::from("restart reload returned no rows"))?;
    if reloaded.sender_name() != Some("Grace Hopper") {
        return Err(format!(
            "T-25 failed: sender name after restart is {:?}",
            reloaded.sender_name()
        )
        .into());
    }
    let after = store.page_after(platform, &room, (41, &id), 10)?;
    if after.first().and_then(UnifiedMessage::sender_name) != Some("Grace Hopper") {
        return Err(String::from("T-25 failed: page_after lost the sender name").into());
    }
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// T-29 review round 1: restored Sending rows, local id uniqueness, the retry
/// transition gate and the echo-before-ack buffer.
fn send_pipeline_round1() -> Result<(), Box<dyn Error>> {
    // (1) A restored Sending row settles to Failed once; a settled row survives.
    let store = Store::open_in_memory()?;
    let platform = Platform::Telegram;
    let room = RoomId::new("room-1");
    let sending = MessageId::new("local-restored");
    let settled = MessageId::new("read-row");
    store.upsert_message(&message(platform, &room, &sending, 10, "never acked"))?;
    let mut settled_message = message(platform, &room, &settled, 11, "acked");
    settled_message.advance_status(MessageStatus::Read);
    store.upsert_message(&settled_message)?;
    // SQLite counts every matched row, settled or not; the statuses below are
    // the real check.
    store.fail_restored_sending()?;
    let rows = store.page_before(platform, &room, None, 10)?;
    let restored = rows
        .iter()
        .find(|row| row.id() == &sending)
        .ok_or_else(|| String::from("T-29 r1 failed: restored row missing"))?;
    if restored.status() != MessageStatus::Failed {
        return Err(String::from("T-29 r1 failed: restored Sending row not Failed").into());
    }
    let kept = rows
        .iter()
        .find(|row| row.id() == &settled)
        .ok_or_else(|| String::from("T-29 r1 failed: settled row missing"))?;
    if kept.status() != MessageStatus::Read {
        return Err(String::from("T-29 r1 failed: settled row regressed").into());
    }

    // (2) Local ids: unique across launches and within a launch.
    if local_id(1, 0, 0) == local_id(2, 7, 9) {
        return Err(String::from("T-29 r1 failed: ids equal across launches").into());
    }
    if local_id(5, 1, 3) == local_id(5, 2, 3) {
        return Err(String::from("T-29 r1 failed: ids equal within a launch").into());
    }
    if local_id(5, 1, 3) == local_id(5, 1, 4) {
        return Err(String::from("T-29 r2 failed: random component ignored").into());
    }

    // (3) The retry transition gate: Failed -> Sending once, then nothing.
    let mut app = AppState::default();
    let local = local_id(9, 1, 0);
    app.reduce(AppAction::SendLocal {
        message: local_send_message(
            platform,
            room.clone(),
            local.clone(),
            20,
            MessageContent::Text(String::from("retry me")),
        ),
    });
    app.reduce(ProviderEvent::MessageStatusUpdated {
        platform,
        room_id: room.clone(),
        message_id: local.clone(),
        status: MessageStatus::Failed,
    });
    if !app.reduce(AppAction::SendRetry {
        platform,
        room_id: room.clone(),
        message_id: local.clone(),
    }) {
        return Err(String::from("T-29 r1 failed: first retry did not transition").into());
    }
    if app.reduce(AppAction::SendRetry {
        platform,
        room_id: room.clone(),
        message_id: local.clone(),
    }) {
        return Err(String::from("T-29 r1 failed: double retry transitioned twice").into());
    }

    // (6) Echo-before-ack: held while in flight, a redelivery dropped, the
    // ack drops the hold, a timeout releases it; idle room / other sender
    // insert normally.
    let mut holds = EchoHolds::default();
    let own_echo = UnifiedMessage::new(
        platform,
        room.clone(),
        MessageId::new("srv-9"),
        30,
        true,
        MessageContent::Text(String::from("echo")),
    );
    let (decision, evicted) = holds.observe(&own_echo, true, 100, 1_000);
    if decision != EchoDecision::Hold || evicted.is_some() {
        return Err(String::from("T-29 r1 failed: own echo not held while in flight").into());
    }
    let (decision, _) = holds.observe(&own_echo, true, 101, 1_000);
    if decision != EchoDecision::Drop {
        return Err(String::from("T-29 r1 failed: echo redelivery not dropped").into());
    }
    // The ack for its server id drops the held echo: nothing left to release.
    holds.drop_ack(own_echo.id(), None);
    if !holds.is_empty() {
        return Err(String::from("T-29 r1 failed: ack did not drop the held echo").into());
    }
    if !holds.expire(2_000).is_empty() {
        return Err(String::from("T-29 r1 failed: acked echo released anyway").into());
    }
    // A hold whose send timed out is released as a normal message.
    holds.observe(&own_echo, true, 100, 1_000);
    if holds.expire(1_200).len() != 1 {
        return Err(String::from("T-29 r1 failed: held echo not released on timeout").into());
    }
    // T-29 review round 2: an echo whose otid matches the ack's otid matches
    // even when the server ids differ; a missing otid never matches.
    let three = MessageId::new("3");
    let four = MessageId::new("4");
    if !echo_matches_otid(Some(&three), Some(&three)) {
        return Err(String::from("T-29 r2 failed: equal otids did not match").into());
    }
    if echo_matches_otid(Some(&three), Some(&four)) {
        return Err(String::from("T-29 r2 failed: different otids matched").into());
    }
    if echo_matches_otid(None, Some(&three)) {
        return Err(String::from("T-29 r2 failed: missing otid matched").into());
    }
    // The ack carries an otid: a hold under that otid is taken for the real
    // replacement row.
    let mut meta_echo = own_echo.clone();
    meta_echo.set_otid(Some(three.clone()));
    holds.observe(&meta_echo, true, 100, 1_000);
    if holds.take_otid(&three).is_none() {
        return Err(String::from("T-29 r2 failed: otid hold not taken").into());
    }
    if holds.take_otid(&three).is_some() {
        return Err(String::from("T-29 r2 failed: otid hold taken twice").into());
    }
    let (decision, _) = holds.observe(&own_echo, false, 10, 1_000);
    if decision != EchoDecision::Insert {
        return Err(String::from("T-29 r1 failed: idle-room echo not inserted").into());
    }
    let other = UnifiedMessage::new(
        platform,
        room.clone(),
        MessageId::new("srv-9"),
        30,
        false,
        MessageContent::Text(String::from("echo")),
    );
    let (decision, _) = holds.observe(&other, true, 10, 1_000);
    if decision != EchoDecision::Insert {
        return Err(String::from("T-29 r1 failed: other-sender echo not inserted").into());
    }

    // The ack replaces the local row: one row, the server id.
    let mut app2 = AppState::default();
    let local2 = local_id(11, 1, 0);
    app2.reduce(AppAction::SendLocal {
        message: local_send_message(
            platform,
            room.clone(),
            local2.clone(),
            40,
            MessageContent::Text(String::from("x")),
        ),
    });
    app2.reduce(AppAction::SendAck {
        platform,
        room_id: room.clone(),
        local_id: local2.clone(),
        message: UnifiedMessage::new(
            platform,
            room.clone(),
            MessageId::new("srv-11"),
            41,
            true,
            MessageContent::Text(String::from("x")),
        ),
    });
    let state = app2
        .room(platform, &room)
        .ok_or("T-29 r1 failed: room missing after ack")?;
    let ids: Vec<&MessageId> = state.messages().map(UnifiedMessage::id).collect();
    if ids.len() != 1 || ids.first().copied() != Some(&MessageId::new("srv-11")) {
        return Err(String::from("T-29 r1 failed: ack did not replace the local row").into());
    }
    // T-29 review round 2: discarding a row drops exactly that row.
    if !app2.room(platform, &room).is_some_and(|state| {
        state
            .messages()
            .any(|message| message.id() == &MessageId::new("srv-11"))
    }) {
        return Err(String::from("T-29 r2 failed: acked row missing before discard").into());
    }
    app2.reduce(AppAction::RowDiscarded {
        platform,
        room_id: room.clone(),
        message_id: MessageId::new("srv-11"),
    });
    let after = app2
        .room(platform, &room)
        .ok_or("T-29 r2 failed: room missing after discard")?;
    if !after.messages().next().is_none() {
        return Err(String::from("T-29 r2 failed: discard kept a row").into());
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    restart_sender_name()?;
    send_pipeline_round1()?;
    let store = Store::open_in_memory()?;
    let platform = Platform::Telegram;
    let room = RoomId::new("room-1");
    let id = MessageId::new("m-1");

    // L2: the same message twice leaves exactly one row.
    let first = message(platform, &room, &id, 10, "hello needle");
    let inserted = store.upsert_message(&first)?;
    let reinserted = store.upsert_message(&first)?;
    if !inserted || reinserted {
        return Err(format!(
            "L2 failed: upsert newness reported inserted={inserted} reinserted={reinserted}"
        )
        .into());
    }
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

    // FTS5 is actually enabled and searchable, one page at a time.
    let page = store.search_page("needle", 0, 10)?;
    if page.hits().is_empty() {
        return Err(String::from("FTS5 search returned no hits for 'needle'").into());
    }
    if page.hits().first().map(UnifiedMessage::id) != Some(&id) {
        return Err(String::from("FTS5 search returned the wrong message").into());
    }
    if page.next_offset() != 1 {
        return Err(format!("search next_offset is {}, expected 1", page.next_offset()).into());
    }
    let empty = store.search_page("needle", page.next_offset(), 10)?;
    if !empty.hits().is_empty() {
        return Err(format!(
            "search page 2 returned {} unexpected rows",
            empty.hits().len()
        )
        .into());
    }
    // Punctuation is not FTS syntax: it must not error, it returns no rows.
    if !store.search_page("!!! - :", 0, 10)?.hits().is_empty() {
        return Err(String::from("punctuation-only search returned rows").into());
    }
    // Paging bounds: zero clamps to one, huge clamps to the cap, offsets add.
    if search_page_size(0) != 1 || search_page_size(SEARCH_PAGE_MAX + 100) != SEARCH_PAGE_MAX {
        return Err(String::from("search page size is not clamped to 1..=MAX").into());
    }
    if search_next_offset(2, 3) != 5 || search_next_offset(0, 0) != 0 {
        return Err(String::from("search next offset does not advance by rows").into());
    }
    // Notification gate: only a live, unmuted, non-self message in another room.
    if !should_notify(false, false, false, true) {
        return Err(String::from("notification gate dropped a valid live toast").into());
    }
    for (from_me, active, muted, live) in [
        (true, false, false, true),
        (false, true, false, true),
        (false, false, true, true),
        (false, false, false, false),
    ] {
        if should_notify(from_me, active, muted, live) {
            return Err(format!(
                "notification gate allowed self={from_me} active={active} muted={muted} live={live}"
            )
            .into());
        }
    }
    // Live vs backfill: an old timestamp, a history flag or pre-watermark is silent.
    let watermark = 1_700_000_000_000_i64;
    if is_live_message(watermark - 1, watermark, false)
        || is_live_message(watermark, watermark, true)
        || !is_live_message(watermark, watermark, false)
        || !is_live_message(watermark + 1, watermark, false)
    {
        return Err(String::from("live/backfill watermark logic is wrong").into());
    }
    // Burst cap: at most INDIVIDUAL_TOASTS individual plus one summary.
    let eligible = INDIVIDUAL_TOASTS + 5;
    let individual = (0..eligible)
        .filter(|index| burst_individual(*index))
        .count();
    if individual != INDIVIDUAL_TOASTS
        || !burst_summary(eligible)
        || burst_summary(INDIVIDUAL_TOASTS)
        || individual + 1 > TOAST_BUDGET
    {
        return Err(format!(
            "burst cap wrong: {individual} individual toasts for {eligible} messages"
        )
        .into());
    }
    // Idempotency: a first live delivery toasts once; the same id redelivered
    // is not new, so notify_decision refuses it.
    let mut once = AppState::default();
    let live_once = message(
        platform,
        &room,
        &MessageId::new("notify-once"),
        watermark + 1,
        "notify once",
    );
    let first_delivery = once.reduce(ProviderEvent::MessageReceived {
        message: live_once.clone(),
    });
    let second_delivery = once.reduce(ProviderEvent::MessageReceived { message: live_once });
    if !first_delivery || second_delivery {
        return Err(
            format!("idempotency failed: first={first_delivery} second={second_delivery}").into(),
        );
    }
    if !notify_decision(false, false, false, true, first_delivery)
        || notify_decision(false, false, false, true, second_delivery)
    {
        return Err(String::from("notify_decision did not gate on first delivery").into());
    }
    // Preview: capped at TOAST_PREVIEW_CHARS, char-safe with an ellipsis.
    let long = "é".repeat(TOAST_PREVIEW_CHARS + 40);
    let preview = toast_preview(&long);
    if preview.chars().count() != TOAST_PREVIEW_CHARS
        || !preview.ends_with('…')
        || preview.len() <= preview.chars().count()
    {
        return Err(format!(
            "preview cap wrong: {} chars, {} bytes",
            preview.chars().count(),
            preview.len()
        )
        .into());
    }
    let markup = toast_preview("a <b> & c > d");
    if markup.contains('<') || markup.contains('>') || markup.contains('&') {
        return Err(String::from("preview kept notification markup").into());
    }
    // Tray totals sum every room's counter.
    if unread_total([2, 3, 0]) != 5 || unread_total(std::iter::empty()) != 0 {
        return Err(String::from("tray unread total does not sum room counters").into());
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
    // The tray total equals the sum of every room's counter on both platforms.
    if state.total_unread(0) != state.unread_count(other, &room) {
        return Err(format!(
            "tray total is {}, expected {}",
            state.total_unread(0),
            state.unread_count(other, &room)
        )
        .into());
    }

    // T-19 review: Remove data purges only that platform. SQLite deletes the
    // rows (and the trigger clears FTS); the reducer clears only that
    // platform's rooms/messages/unread and disconnects its slot.
    let purge_store = Store::open_in_memory()?;
    let tg_purge_room = RoomId::new("tg-purge-room");
    let wa_keep_room = RoomId::new("wa-keep-room");
    purge_store.upsert_message(&message(
        Platform::Telegram,
        &tg_purge_room,
        &MessageId::new("tg-purge"),
        40,
        "purge-only needle",
    ))?;
    purge_store.upsert_message(&message(
        Platform::WhatsApp,
        &wa_keep_room,
        &MessageId::new("wa-keep"),
        41,
        "keep-only needle",
    ))?;
    let removed = purge_store.purge_platform(Platform::Telegram)?;
    if removed != 1 {
        return Err(format!("purge removed {removed} rows, expected 1").into());
    }
    if purge_store.message_count(Platform::Telegram, &tg_purge_room)? != 0 {
        return Err(String::from("purge left Telegram rows behind").into());
    }
    if purge_store.message_count(Platform::WhatsApp, &wa_keep_room)? != 1 {
        return Err(String::from("purge removed another platform's rows").into());
    }
    if !purge_store
        .search_page("purge-only needle", 0, 10)?
        .hits()
        .is_empty()
    {
        return Err(String::from("purge left a Telegram FTS row behind").into());
    }
    if purge_store
        .search_page("keep-only needle", 0, 10)?
        .hits()
        .is_empty()
    {
        return Err(String::from("purge removed another platform's FTS row").into());
    }

    // T-26: the release demo cleanup deletes exact (platform, room id) pairs
    // only, and the settings flag makes it run once.
    let demo_store = Store::open_in_memory()?;
    let Some((demo_platform, demo_room)) = DEMO_ROOMS.first().copied() else {
        return Err(String::from("DEMO_ROOMS is empty").into());
    };
    let demo_room = RoomId::new(demo_room);
    demo_store.upsert_message(&message(
        demo_platform,
        &demo_room,
        &MessageId::new("demo-1"),
        50,
        "demo needle",
    ))?;
    // The same id on another network is a different room (L5): it must survive.
    let other_platform = Platform::WhatsApp;
    demo_store.upsert_message(&message(
        other_platform,
        &demo_room,
        &MessageId::new("demo-1"),
        51,
        "other platform needle",
    ))?;
    let real_room = RoomId::new("real-room-42");
    demo_store.upsert_message(&message(
        Platform::Telegram,
        &real_room,
        &MessageId::new("real-1"),
        52,
        "real needle",
    ))?;
    if demo_store.purge_demo_rows()? != 1 {
        return Err(String::from("demo cleanup did not remove exactly the demo pair").into());
    }
    if demo_store.message_count(demo_platform, &demo_room)? != 0 {
        return Err(String::from("demo cleanup left the demo room behind").into());
    }
    if demo_store.message_count(other_platform, &demo_room)? != 1 {
        return Err(String::from("demo cleanup removed the same id on another platform").into());
    }
    if demo_store.message_count(Platform::Telegram, &real_room)? != 1 {
        return Err(String::from("demo cleanup removed a real room").into());
    }
    if demo_store.purge_demo_rows()? != 0 {
        return Err(String::from("demo cleanup ran twice").into());
    }
    if !demo_store
        .search_page("demo needle", 0, 10)?
        .hits()
        .is_empty()
    {
        return Err(String::from("demo cleanup left an FTS row behind").into());
    }
    if !seed_purge_needed(false, false)
        || seed_purge_needed(true, false)
        || seed_purge_needed(false, true)
    {
        return Err(String::from("seed_purge_needed must run once, release only").into());
    }

    let mut purge_state = AppState::default();
    for platform in [Platform::Telegram, Platform::WhatsApp] {
        purge_state.reduce(ProviderEvent::AuthChanged {
            platform,
            state: chat_core::AuthState::Connected,
            detail: None,
            flow_id: None,
        });
    }
    purge_state.reduce(ProviderEvent::RoomUpserted {
        room: Room {
            id: tg_purge_room.clone(),
            platform: Platform::Telegram,
            name: String::from("Telegram purge"),
        },
    });
    purge_state.reduce(ProviderEvent::RoomUpserted {
        room: Room {
            id: wa_keep_room.clone(),
            platform: Platform::WhatsApp,
            name: String::from("WhatsApp keep"),
        },
    });
    purge_state.reduce(AppAction::MessageArrived {
        message: message(
            Platform::Telegram,
            &tg_purge_room,
            &MessageId::new("tg-purge"),
            40,
            "purge-only needle",
        ),
        is_new_row: true,
    });
    purge_state.reduce(AppAction::MessageArrived {
        message: message(
            Platform::WhatsApp,
            &wa_keep_room,
            &MessageId::new("wa-keep"),
            41,
            "keep-only needle",
        ),
        is_new_row: true,
    });
    purge_state.reduce(AppAction::PlatformPurged {
        platform: Platform::Telegram,
    });
    if purge_state
        .room(Platform::Telegram, &tg_purge_room)
        .is_some()
    {
        return Err(String::from("purge left the Telegram room in AppState").into());
    }
    if purge_state
        .room(Platform::WhatsApp, &wa_keep_room)
        .is_none()
    {
        return Err(String::from("purge removed the WhatsApp room").into());
    }
    if purge_state.unread_count(Platform::WhatsApp, &wa_keep_room) == 0 {
        return Err(String::from("purge cleared another platform's unread").into());
    }
    if purge_state.auth_state(Platform::Telegram) != chat_core::AuthState::Disconnected {
        return Err(String::from("purge did not disconnect the purged platform").into());
    }
    if purge_state.auth_state(Platform::WhatsApp) != chat_core::AuthState::Connected {
        return Err(String::from("purge disconnected another platform").into());
    }

    // T-36 FIX: the upsert's newness guard — an older redelivery keeps the
    // newer stored ts/body; a newer one replaces them. The RAM reducer uses
    // the same rule (newer_ts_wins).
    let guard_store = Store::open_in_memory()?;
    let guard_room = RoomId::new("t36-guard");
    let guard_id = MessageId::new("t36-1");
    guard_store.upsert_message(&message(
        Platform::Telegram,
        &guard_room,
        &guard_id,
        100,
        "newer body",
    ))?;
    guard_store.upsert_message(&message(
        Platform::Telegram,
        &guard_room,
        &guard_id,
        90,
        "older body",
    ))?;
    let guarded = guard_store.page_before(Platform::Telegram, &guard_room, None, 10)?;
    let stored = guarded.first().ok_or("guard room has no rows")?;
    if stored.timestamp() != 100
        || stored.content() != &MessageContent::Text(String::from("newer body"))
    {
        return Err("older redelivery rolled the row back".into());
    }
    guard_store.upsert_message(&message(
        Platform::Telegram,
        &guard_room,
        &guard_id,
        110,
        "newest body",
    ))?;
    let newest = guard_store.page_before(Platform::Telegram, &guard_room, None, 10)?;
    if newest.first().map(UnifiedMessage::timestamp) != Some(110) {
        return Err("newer redelivery did not replace the row".into());
    }
    let mut guard_state = AppState::default();
    guard_state.reduce(ProviderEvent::MessageReceived {
        message: message(Platform::Telegram, &guard_room, &guard_id, 100, "ram newer"),
    });
    guard_state.reduce(ProviderEvent::MessageReceived {
        message: message(Platform::Telegram, &guard_room, &guard_id, 90, "ram older"),
    });
    let ram_stored = guard_state
        .room(Platform::Telegram, &guard_room)
        .and_then(|state| {
            state
                .messages()
                .find(|stored| stored.id() == &guard_id)
                .cloned()
        })
        .ok_or("RAM lost the guarded message")?;
    if ram_stored.timestamp() != 100
        || ram_stored.content() != &MessageContent::Text(String::from("ram newer"))
    {
        return Err("RAM moved the row back on an older redelivery".into());
    }

    println!("store_smoke: OK");
    Ok(())
}
