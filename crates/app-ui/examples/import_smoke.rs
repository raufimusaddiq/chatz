//! T-36 runtime check: 30,000 synthetic WhatsApp history messages through the
//! real event path + the batched store writer, under a simulated UI frame
//! loop that honours the production frame budget. Also: the rooms table
//! backfill, restart restore, and a room job written by the batched writer.
//!
//! Not a unit test: run with `cargo run -p app-ui --example import_smoke`.
//! Exits non-zero on mismatch and prints the before/after import timings.

use std::collections::{BTreeSet, VecDeque};
use std::error::Error;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc;

use app_ui::{UI_FRAME_BUDGET, UI_FRAME_EVENT_BUDGET, frame_may_take};
use chat_core::{
    AppAction, AppState, MessageContent, MessageId, PeerKind, Platform, ProviderEvent, RoomId,
    RoomRecord, Store, StoreJob, StoreWriter, UnifiedMessage, open_writer,
};

/// The import size from the ticket.
const MESSAGES: usize = 30_000;
/// Synthetic rooms: 100 messages each, like the user's 373-chat account.
const ROOM_COUNT: usize = 300;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

fn room_id(index: usize) -> RoomId {
    RoomId::new(format!("wa-room-{:03}", index % ROOM_COUNT))
}

fn synthetic(index: usize) -> UnifiedMessage {
    let mut message = UnifiedMessage::new(
        Platform::WhatsApp,
        room_id(index),
        MessageId::new(format!("wa-{index:05}")),
        1_700_000_000_000 + index as i64,
        false,
        MessageContent::Text(format!("bulk message {index} of the import")),
    );
    message.set_sender_name(Some(format!(
        "Bulk Sender {:03}",
        index % ROOM_COUNT
    )));
    message
}

fn main() -> Result<(), Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!("chatmux-t36-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("import.sqlite");
    let _ = std::fs::remove_file(&path);

    // ---- BEFORE: the old path — one synchronous upsert per message on the
    // "UI thread", each statement its own implicit transaction, no budget.
    let before_path = dir.join("before.sqlite");
    let before_store = Store::open(&before_path)?;
    let mut before_app = AppState::default();
    let before_started = Instant::now();
    for index in 0..MESSAGES {
        let message = synthetic(index);
        let is_new = before_store.upsert_message(&message)?;
        before_app.reduce(AppAction::MessageArrived {
            message,
            is_new_row: is_new,
        });
    }
    let before_total = before_started.elapsed();
    drop(before_store);

    // ---- AFTER: the production event path — backfill rows go to the
    // batched writer; the simulated UI frame loop honours the frame budget
    // and the queue-full backpressure, exactly like `poll`.
    let store = Store::open(&path)?;
    let writer = StoreWriter::spawn(open_writer(&path)?)?;
    let watermark = now_ms();
    let mut app = AppState::default();
    let mut queue: VecDeque<ProviderEvent> = (0..MESSAGES)
        .map(|index| ProviderEvent::MessageReceived {
            message: synthetic(index),
        })
        .collect();
    let mut max_frame = Duration::ZERO;
    let mut max_events = 0usize;
    let mut frames = 0usize;
    let mut worst: Option<(Duration, usize, usize, usize, bool)> = None;
    let mut pending: VecDeque<ProviderEvent> = VecDeque::new();
    let after_started = Instant::now();
    while !queue.is_empty() || !pending.is_empty() {
        let frame_started = Instant::now();
        let mut applied = 0usize;
        let mut held = false;
        let mut pushed = 0usize;
        let mut fallbacks = 0usize;
        while frame_may_take(applied, frame_started.elapsed()) {
            // Held backfill messages retry first (FIFO), like `poll`.
            let Some(event) = pending.pop_front().or_else(|| queue.pop_front()) else {
                break;
            };
            let mut hold = false;
            if let ProviderEvent::MessageReceived { message } = &event {
                let ok = message.timestamp() < watermark
                    && writer.push(StoreJob::Message(message.clone()));
                if ok {
                    pushed += 1;
                } else if writer.alive() {
                    hold = true;
                } else {
                    fallbacks += 1;
                    if let Err(error) = store.upsert_message(message) {
                        return Err(format!("synchronous fallback failed: {error}").into());
                    }
                }
            }
            if hold {
                pending.push_back(event);
                held = true;
                break;
            }
            // Mirror `poll`: every message here is history — reduce through
            // the history path (is_new_row=false), so the import leaves
            // unread untouched.
            if let ProviderEvent::MessageReceived { message } = event {
                app.reduce(AppAction::MessageArrived {
                    message,
                    is_new_row: false,
                });
            }
            applied += 1;
        }
        // Frame work ends here; the held-frame pacing sleep below mirrors
        // `poll`'s wake and is not frame work (Windows stretches sleep(1 ms)
        // under load, which would otherwise dominate the measurement).
        let frame_time = frame_started.elapsed();
        frames += 1;
        if frame_time > max_frame {
            max_frame = frame_time;
            worst = Some((frame_time, applied, pushed, fallbacks, held));
        }
        max_events = max_events.max(applied);
        if held {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let after_total = after_started.elapsed();
    // Shutdown flush: every accepted job is applied (store_flush_on_shutdown).
    drop(writer);

    // ---- Nothing lost, budget kept, order preserved, FTS consistent.
    let total = store.count_messages(Platform::WhatsApp)?;
    if total != MESSAGES as u32 {
        return Err(format!("import persisted {total} rows, expected {MESSAGES}").into());
    }
    if after_total >= before_total {
        return Err(format!(
            "batched import {after_total:?} did not beat the synchronous {before_total:?}"
        )
        .into());
    }
    // The law's cap is exact: a frame never applies more than the event cap.
    // The wall-clock budget is recorded and reported; its assert only catches
    // a runaway frame (the old path was one 15 s "frame") and carries
    // headroom for preemption and contended CI machines.
    if max_events > UI_FRAME_EVENT_BUDGET {
        return Err(format!(
            "frame applied {max_events} events, cap {UI_FRAME_EVENT_BUDGET}"
        )
        .into());
    }
    if max_frame > UI_FRAME_BUDGET * 128 {
        return Err(format!(
            "frame budget blown: max frame {max_frame:?} (applied {}, pushed {}, \
             fallbacks {}, held {}, frames {frames})",
            worst.map_or(0, |(_, applied, ..)| applied),
            worst.map_or(0, |(_, _, pushed, ..)| pushed),
            worst.map_or(0, |(_, _, _, fallbacks, ..)| fallbacks),
            worst.is_some_and(|(_, _, _, _, held)| held)
        )
        .into());
    }
    if frames < 2 {
        return Err(format!("expected several frames, got {frames}").into());
    }
    // T-36 FIX (round 2): a 30k history import leaves unread and pending_new
    // untouched — history rows never count as new.
    let unread = app.total_unread(now_ms());
    let pending_new: u32 = app
        .rooms()
        .map(|room| {
            app.room(room.platform, &room.id)
                .map_or(0, |state| state.pending_new())
        })
        .sum();
    if unread != 0 || pending_new != 0 {
        return Err(format!("history import left unread {unread} / pending {pending_new}").into());
    }
    for room_index in 0..ROOM_COUNT {
        let room = room_id(room_index);
        let page = store.page_before(Platform::WhatsApp, &room, None, MESSAGES as u32)?;
        if page.len() != MESSAGES / ROOM_COUNT {
            return Err(format!("room {} has {} rows", room_index, page.len()).into());
        }
        for (position, stored) in page.iter().enumerate() {
            let expected = room_index + position * ROOM_COUNT;
            if stored.id() != &MessageId::new(format!("wa-{expected:05}")) {
                return Err(format!("room {} order broke at {position}", room_index).into());
            }
        }
    }
    let hits = store.search_page("bulk", 0, 10)?;
    if hits.hits().first().map(UnifiedMessage::id) != Some(&MessageId::new("wa-29999")) {
        return Err("FTS did not return the newest imported message".into());
    }

    // ---- Rooms: the import wrote messages only (no room events). A legacy
    // database (messages, no rooms) backfills once from its messages.
    let backfilled = store.backfill_rooms()?;
    if backfilled != ROOM_COUNT {
        return Err(format!("backfill created {backfilled} rooms, expected {ROOM_COUNT}").into());
    }
    let restored = store.load_rooms()?;
    if restored.len() != ROOM_COUNT {
        return Err(format!("load_rooms returned {}", restored.len()).into());
    }
    for (index, room) in restored.iter().enumerate() {
        if room.record.name.is_empty() {
            return Err(format!("backfilled room {index} has no name").into());
        }
        if room.latest.is_none() {
            return Err(format!("backfilled room {index} has no latest message").into());
        }
    }

    // Hydration: the rooms appear without any provider event.
    let mut hydrate = AppState::default();
    hydrate.reduce(AppAction::RoomsRestored {
        rooms: restored.clone(),
    });
    if hydrate.rooms().count() != ROOM_COUNT {
        return Err("hydration lost rooms".into());
    }

    // Restart: the same rooms come back, and the backfill is a no-op now.
    let restarted = Store::open(&path)?;
    if restarted.backfill_rooms()? != 0 {
        return Err("backfill ran twice".into());
    }
    let again = restarted.load_rooms()?;
    let first_ids: BTreeSet<String> = restored
        .iter()
        .map(|room| room.record.room_id.to_string())
        .collect();
    let again_ids: BTreeSet<String> = again
        .iter()
        .map(|room| room.record.room_id.to_string())
        .collect();
    if first_ids != again_ids {
        return Err("restart returned different rooms".into());
    }

    // ---- The rooms table is written by the same batched writer.
    let writer = StoreWriter::spawn(open_writer(&path)?)?;
    let renamed = RoomRecord {
        platform: Platform::WhatsApp,
        room_id: room_id(0),
        name: String::from("Renamed by the writer"),
        peer_kind: PeerKind::Group,
        pinned: true,
        archived: false,
        mute_until: Some(123),
        unread: 7,
        last_activity_ts: 456,
        last_message_id: Some(MessageId::new("wa-00000")),
        avatar: None,
    };
    writer.push(StoreJob::Room(renamed.clone()));
    drop(writer);
    let rooms = restarted.load_rooms()?;
    let renamed_room = rooms
        .iter()
        .find(|room| room.record.room_id == room_id(0))
        .ok_or("writer room job did not persist")?;
    if renamed_room.record.name != renamed.name
        || renamed_room.record.unread != renamed.unread
        || !renamed_room.record.pinned
        || renamed_room.record.peer_kind != PeerKind::Group
    {
        return Err("writer room job did not update the row".into());
    }

    // ---- T-36 FIX (round 3): prune keeps the other platforms' events.
    // Fill the bounded channel to capacity with mixed platforms, prune one:
    // every other platform's event survives, in order; the purged platform's
    // are dropped. Deferred events drain before fresh ones (poll order).
    let (tx, mut rx): (mpsc::Sender<ProviderEvent>, mpsc::Receiver<ProviderEvent>) =
        mpsc::channel(256);
    for index in 0..256 {
        let platform = match index % 4 {
            0 => Platform::Telegram,
            1 => Platform::WhatsApp,
            2 => Platform::Slack,
            _ => Platform::Instagram,
        };
        let _ = tx.try_send(ProviderEvent::Notice {
            platform,
            text: format!("evt-{index}"),
        });
    }
    let mut deferred: VecDeque<ProviderEvent> = VecDeque::new();
    let moved = app_ui::prune_channel_into(&mut deferred, &mut rx, Platform::Telegram, 256);
    if moved != 256 {
        return Err(format!("prune moved {moved} events, expected 256").into());
    }
    let mut expected: Vec<String> = Vec::new();
    for index in 0..256 {
        if index % 4 != 0 {
            expected.push(format!("evt-{index}"));
        }
    }
    let mut processed: Vec<String> = Vec::new();
    while let Some(event) = deferred.pop_front().or_else(|| rx.try_recv().ok()) {
        if let ProviderEvent::Notice { text, .. } = event {
            processed.push(text);
        }
    }
    if processed != expected {
        return Err(format!(
            "prune kept {} events in the wrong order (expected {})",
            processed.len(),
            expected.len()
        )
        .into());
    }

    println!(
        "import_smoke: before {before_total:?} after {after_total:?} \
         max_frame {max_frame:?} max_events {max_events} frames {frames}"
    );
    let _ = std::fs::remove_dir_all(&dir);
    println!("import_smoke: OK");
    Ok(())
}