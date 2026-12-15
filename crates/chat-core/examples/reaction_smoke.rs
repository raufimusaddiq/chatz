//! Item 9 runtime check: reaction laws, the reducer, SQLite persistence and
//! the writer's reaction job. Not a unit test: run with
//! `cargo run -p chat-core --example reaction_smoke`. Exits non-zero on
//! mismatch.
//!
//! The law values mirror `spec/LAWS.bend` (apply_reaction /
//! reaction_next_present / reaction_rolled_back) one-to-one; the store checks
//! use a real file so the restart path and the migration run for real.

use std::error::Error;

use chat_core::{
    AppAction, AppState, MessageContent, MessageId, Platform, ProviderEvent, RoomId, Store,
    StoreJob, StoreWriter, UnifiedMessage, apply_reaction, open_writer, reaction_next_present,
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

fn check(condition: bool, what: &str) -> Result<(), Box<dyn Error>> {
    if condition {
        Ok(())
    } else {
        Err(what.to_owned().into())
    }
}

fn owned(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

/// The pure laws, straight off spec/LAWS.bend.
fn law_checks() -> Result<(), Box<dyn Error>> {
    // reaction_add_absent_adds
    check(
        apply_reaction(&[], "\u{1f44d}", true) == owned(&["\u{1f44d}"]),
        "add on an absent emoji adds it once",
    )?;
    // reaction_add_dedups
    check(
        apply_reaction(&owned(&["\u{1f44d}", "\u{1f44d}"]), "\u{1f44d}", true)
            == owned(&["\u{1f44d}"]),
        "add collapses duplicates to one",
    )?;
    // reaction_add_idempotent
    check(
        apply_reaction(
            &apply_reaction(&owned(&["\u{1f600}"]), "\u{1f44d}", true),
            "\u{1f44d}",
            true,
        ) == owned(&["\u{1f44d}", "\u{1f600}"]),
        "add twice equals add once",
    )?;
    // reaction_remove_removes
    check(
        apply_reaction(&owned(&["\u{1f44d}"]), "\u{1f44d}", false).is_empty(),
        "remove deletes the emoji",
    )?;
    // reaction_remove_idempotent
    check(
        apply_reaction(
            &apply_reaction(&owned(&["\u{1f44d}", "\u{1f600}"]), "\u{1f44d}", false),
            "\u{1f44d}",
            false,
        ) == owned(&["\u{1f600}"]),
        "remove twice equals remove once",
    )?;
    // reaction_sync_last_write_wins
    check(
        apply_reaction(
            &apply_reaction(&owned(&["\u{1f600}"]), "\u{1f44d}", true),
            "\u{1f44d}",
            false,
        ) == owned(&["\u{1f600}"]),
        "add-then-remove returns the set unchanged",
    )?;
    // reaction_toggle_picks_absent / reaction_toggle_clears_present
    check(
        reaction_next_present(&[], "\u{1f44d}") && !reaction_next_present(&owned(&["\u{1f44d}"]), "\u{1f44d}"),
        "the picker flips membership",
    )?;
    // reaction_failure_rolls_back: the complement restores the set.
    check(
        apply_reaction(
            &apply_reaction(&owned(&["\u{1f600}"]), "\u{1f44d}", true),
            "\u{1f44d}",
            false,
        ) == owned(&["\u{1f600}"]),
        "a failed add rolls the set back",
    )?;
    Ok(())
}

/// The reducer: one mutation path, idempotent, unknown ids are no-ops.
fn reducer_checks() -> Result<(), Box<dyn Error>> {
    let platform = Platform::Telegram;
    let room = RoomId::new("tg-reactions");
    let id = MessageId::new("tg-r1");
    let mut app = AppState::default();
    app.reduce(ProviderEvent::MessageReceived {
        message: message(platform, &room, &id, 42, "react to me"),
    });

    let toggle = |app: &mut AppState, emoji: &str, present: bool| -> bool {
        app.reduce(AppAction::ReactionChanged {
            platform,
            room_id: room.clone(),
            message_id: id.clone(),
            emoji: emoji.to_owned(),
            present,
        })
    };
    let reactions_of = |app: &AppState| -> Vec<String> {
        app.room(platform, &room)
            .and_then(|state| {
                state
                    .messages()
                    .find(|stored| stored.id() == &id)
                    .map(|stored| stored.reactions().to_vec())
            })
            .unwrap_or_default()
    };

    check(toggle(&mut app, "\u{1f44d}", true), "a reaction on a known row changes")?;
    check(
        reactions_of(&app) == owned(&["\u{1f44d}"]),
        "the reducer added the emoji",
    )?;
    // A duplicated remote add is a no-op on the set (idempotence).
    check(toggle(&mut app, "\u{1f44d}", true), "a duplicate add still applies")?;
    check(
        reactions_of(&app) == owned(&["\u{1f44d}"]),
        "the duplicate add did not duplicate",
    )?;
    // The remove leg.
    check(toggle(&mut app, "\u{1f44d}", false), "the remove leg applies")?;
    check(reactions_of(&app).is_empty(), "the remove leg cleared the emoji")?;
    // An unknown message id changes nothing.
    let unknown = app.reduce(AppAction::ReactionChanged {
        platform,
        room_id: room.clone(),
        message_id: MessageId::new("tg-missing"),
        emoji: String::from("\u{1f44d}"),
        present: true,
    });
    check(!unknown, "an unknown message id is a no-op")?;
    Ok(())
}

/// SQLite persistence: the set survives a restart through the upsert, the
/// targeted toggle and the startup hydration path. Real file on purpose.
fn persistence_checks() -> Result<(), Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!("chatmux-reactions-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("reactions.sqlite");
    let _ = std::fs::remove_file(&path);
    let platform = Platform::Telegram;
    let room = RoomId::new("tg-persist");
    let id = MessageId::new("tg-p1");

    {
        let store = Store::open(&path)?;
        let mut fresh = message(platform, &room, &id, 42, "persisted reactions");
        fresh.set_reactions(owned(&["\u{1f600}", "\u{1f44d}"]));
        store.upsert_message(&fresh)?;
        // The targeted toggle (the writer job's synchronous twin).
        check(
            store.toggle_reaction(platform, &room, &id, "\u{1f600}", true)?,
            "toggle_reaction reported the row",
        )?;
        check(
            !store.toggle_reaction(platform, &room, &MessageId::new("tg-gone"), "\u{1f600}", true)?,
            "toggle_reaction reported a missing row",
        )?;
        // An empty payload never erases the stored set (the upsert CASE).
        store.upsert_message(&message(platform, &room, &id, 42, "persisted reactions"))?;
        // The remove leg of the targeted toggle.
        check(
            store.toggle_reaction(platform, &room, &id, "\u{1f600}", false)?,
            "the remove leg reported the row",
        )?;
    }

    let store = Store::open(&path)?;
    store.backfill_rooms()?;
    let page = store.page_before(platform, &room, None, 10)?;
    let reloaded = page
        .first()
        .ok_or_else(|| String::from("restart reload returned no rows"))?;
    check(
        reloaded.reactions() == &["\u{1f44d}"][..],
        &format!(
            "restart lost the reactions: {:?}",
            reloaded.reactions()
        ),
    )?;
    // The hydration path carries them too.
    let rooms = store.load_rooms()?;
    let latest = rooms
        .first()
        .and_then(|restored| restored.latest.clone())
        .ok_or_else(|| String::from("load_rooms returned no room"))?;
    check(
        latest.reactions() == &["\u{1f44d}"][..],
        "load_rooms lost the reactions",
    )?;
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// The batched writer applies a reaction job in order, like every other job.
fn writer_checks() -> Result<(), Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!("chatmux-reactions-w-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("writer.sqlite");
    let _ = std::fs::remove_file(&path);
    let platform = Platform::WhatsApp;
    let room = RoomId::new("wa-w1");
    let id = MessageId::new("wa-w1-m1");

    let reader = Store::open(&path)?;
    reader.upsert_message(&message(platform, &room, &id, 7, "written reactions"))?;
    drop(reader);

    {
        let conn = open_writer(&path)?;
        let writer = StoreWriter::spawn(conn)?;
        writer.push(StoreJob::Reaction {
            platform,
            room_id: room.clone(),
            message_id: id.clone(),
            emoji: String::from("\u{1f389}"),
            present: true,
        });
        // Drop flushes the queue before the worker exits.
        drop(writer);
    }

    let store = Store::open(&path)?;
    let page = store.page_before(platform, &room, None, 10)?;
    let stored = page
        .first()
        .ok_or_else(|| String::from("writer room has no rows"))?;
    check(
        stored.reactions() == &["\u{1f389}"][..],
        &format!(
            "the writer job did not apply: {:?}",
            stored.reactions()
        ),
    )?;
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    law_checks()?;
    reducer_checks()?;
    persistence_checks()?;
    writer_checks()?;
    println!("reaction_smoke: OK");
    Ok(())
}