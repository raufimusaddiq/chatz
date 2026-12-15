//! SQLite cache and source of truth for older history.
//!
//! L2 is reinforced by `PRIMARY KEY (platform, room_id, id)` plus an
//! `ON CONFLICT DO UPDATE`. L1 is enforced in SQL by mirroring
//! `transition_status` exactly: Read and Failed never change, Failed is only
//! accepted from Sending, and everything else moves forward only. FTS5 indexes
//! text bodies.

use rusqlite::{Connection, OptionalExtension, params};

use crate::avatar::AvatarRef;
use crate::model::{MessageContent, MessageId, MessageStatus, PeerKind, Platform, RoomId, UnifiedMessage};
use crate::provider::CoreError;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS messages (
    platform TEXT NOT NULL,
    room_id TEXT NOT NULL,
    id TEXT NOT NULL,
    ts INTEGER NOT NULL,
    is_from_me INTEGER NOT NULL,
    sender_name TEXT NOT NULL DEFAULT '',
    sender_id TEXT NOT NULL DEFAULT '',
    body TEXT NOT NULL DEFAULT '',
    content_json TEXT NOT NULL,
    status TEXT NOT NULL,
    media_json TEXT NOT NULL DEFAULT '',
    reactions_json TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (platform, room_id, id)
);
-- T-36: the room list persists. Written by the batched store writer on every
-- room-upsert / dialog-upsert / contact-name update; read back at startup
-- before providers connect. Additive: existing databases gain the table on
-- the next open.
CREATE TABLE IF NOT EXISTS rooms (
    platform TEXT NOT NULL,
    room_id TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    peer_kind TEXT NOT NULL DEFAULT 'user',
    pinned INTEGER NOT NULL DEFAULT 0,
    archived INTEGER NOT NULL DEFAULT 0,
    mute_until INTEGER NOT NULL DEFAULT 0,
    unread INTEGER NOT NULL DEFAULT 0,
    last_activity_ts INTEGER NOT NULL DEFAULT 0,
    last_message_id TEXT NOT NULL DEFAULT '',
    avatar_json TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (platform, room_id)
);
-- T-47: persisted contact/sender names and avatars, restored on startup.
CREATE TABLE IF NOT EXISTS contacts (
    platform TEXT NOT NULL,
    owner_id TEXT NOT NULL,
    full_name TEXT NOT NULL DEFAULT '',
    push_name TEXT NOT NULL DEFAULT '',
    avatar_json TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (platform, owner_id)
);
CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(body);
CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts(rowid, body) VALUES (new.rowid, new.body);
END;
CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
    DELETE FROM messages_fts WHERE rowid = old.rowid;
END;
CREATE TRIGGER IF NOT EXISTS messages_au AFTER UPDATE ON messages BEGIN
    DELETE FROM messages_fts WHERE rowid = old.rowid;
    INSERT INTO messages_fts(rowid, body) VALUES (new.rowid, new.body);
END;
"#;

// The CASE mirrors transition_status 1-to-1:
//   read/failed  -> unchanged
//   sending      -> excluded (any next state, including failed)
//   sent         -> delivered/read only
//   delivered    -> read only
pub(crate) const UPSERT_SQL: &str = r#"
INSERT INTO messages (platform, room_id, id, ts, is_from_me, sender_name, sender_id, body, content_json, status, media_json, reactions_json)
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
ON CONFLICT(platform, room_id, id) DO UPDATE SET
    -- T-36: newness guard — an older write does not roll the row back; only
    -- an equal-or-newer ts replaces the payload. Mirrors
    -- chat_core::state::newer_ts_wins.
    ts = CASE WHEN excluded.ts >= messages.ts THEN excluded.ts ELSE messages.ts END,
    is_from_me = excluded.is_from_me,
    sender_name = CASE
        WHEN excluded.ts >= messages.ts AND excluded.sender_name <> '' THEN excluded.sender_name
        ELSE messages.sender_name
    END,
    sender_id = CASE
        WHEN excluded.ts >= messages.ts AND excluded.sender_id <> '' THEN excluded.sender_id
        ELSE messages.sender_id
    END,
    body = CASE WHEN excluded.ts >= messages.ts THEN excluded.body ELSE messages.body END,
    content_json = CASE WHEN excluded.ts >= messages.ts THEN excluded.content_json ELSE messages.content_json END,
    media_json = CASE
        WHEN excluded.ts >= messages.ts AND excluded.media_json <> '' THEN excluded.media_json
        ELSE messages.media_json
    END,
    -- Item 9: a non-empty server set refreshes the row; an empty payload
    -- never erases reactions (removals arrive as targeted reaction jobs).
    reactions_json = CASE
        WHEN excluded.ts >= messages.ts AND excluded.reactions_json <> '' THEN excluded.reactions_json
        ELSE messages.reactions_json
    END,
    status = CASE messages.status
        WHEN 'read' THEN 'read'
        WHEN 'failed' THEN 'failed'
        WHEN 'sending' THEN excluded.status
        WHEN 'sent' THEN CASE excluded.status
            WHEN 'delivered' THEN 'delivered'
            WHEN 'read' THEN 'read'
            ELSE 'sent'
        END
        WHEN 'delivered' THEN CASE excluded.status
            WHEN 'read' THEN 'read'
            ELSE 'delivered'
        END
        ELSE excluded.status
    END
"#;

pub(crate) const STATUS_SQL: &str = r#"
UPDATE messages SET status = CASE status
    WHEN 'read' THEN 'read'
    WHEN 'failed' THEN 'failed'
    WHEN 'sending' THEN ?4
    WHEN 'sent' THEN CASE ?4
        WHEN 'delivered' THEN 'delivered'
        WHEN 'read' THEN 'read'
        ELSE 'sent'
    END
    WHEN 'delivered' THEN CASE ?4
        WHEN 'read' THEN 'read'
        ELSE 'delivered'
    END
    ELSE ?4
END
WHERE platform = ?1 AND room_id = ?2 AND id = ?3
"#;

const LATEST_SQL: &str = r#"
SELECT platform, room_id, id, ts, is_from_me, sender_name, sender_id, content_json, status, media_json, reactions_json
FROM messages
WHERE platform = ?1 AND room_id = ?2
ORDER BY ts DESC, id DESC
LIMIT ?3
"#;

const BEFORE_SQL: &str = r#"
SELECT platform, room_id, id, ts, is_from_me, sender_name, sender_id, content_json, status, media_json, reactions_json
FROM messages
WHERE platform = ?1 AND room_id = ?2
  AND (ts < ?3 OR (ts = ?3 AND id < ?4))
ORDER BY ts DESC, id DESC
LIMIT ?5
"#;

const AFTER_SQL: &str = r#"
SELECT platform, room_id, id, ts, is_from_me, sender_name, sender_id, content_json, status, media_json, reactions_json
FROM messages
WHERE platform = ?1 AND room_id = ?2
  AND (ts > ?3 OR (ts = ?3 AND id > ?4))
ORDER BY ts ASC, id ASC
LIMIT ?5
"#;

const AT_SQL: &str = r#"
SELECT platform, room_id, id, ts, is_from_me, sender_name, sender_id, content_json, status, media_json, reactions_json
FROM messages
WHERE platform = ?1 AND room_id = ?2
  AND (ts < ?3 OR (ts = ?3 AND id <= ?4))
ORDER BY ts DESC, id DESC
LIMIT ?5
"#;

const SEARCH_SQL: &str = r#"
SELECT m.platform, m.room_id, m.id, m.ts, m.is_from_me, m.sender_name, m.sender_id, m.content_json, m.status, m.media_json, m.reactions_json
FROM messages_fts
JOIN messages m ON m.rowid = messages_fts.rowid
WHERE messages_fts MATCH ?1
ORDER BY m.ts DESC, m.id DESC
LIMIT ?2 OFFSET ?3
"#;

/// T-36: the rooms upsert. The batched writer (and the synchronous fallback)
/// apply it per room record; a later job always wins, so provider updates
/// override stored rows (rooms_merge_provider_wins_newer).
pub(crate) const ROOMS_UPSERT_SQL: &str = r#"
INSERT INTO rooms (platform, room_id, name, peer_kind, pinned, archived, mute_until, unread, last_activity_ts, last_message_id, avatar_json)
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
ON CONFLICT(platform, room_id) DO UPDATE SET
    name = excluded.name,
    peer_kind = excluded.peer_kind,
    pinned = excluded.pinned,
    archived = excluded.archived,
    mute_until = excluded.mute_until,
    unread = excluded.unread,
    last_activity_ts = excluded.last_activity_ts,
    last_message_id = excluded.last_message_id,
    avatar_json = excluded.avatar_json
"#;

/// T-47: contact/sender name upsert; keeps existing avatar_json and non-empty
/// full/push names separate.
pub(crate) const CONTACTS_NAME_UPSERT_SQL: &str = r#"
INSERT INTO contacts (platform, owner_id, full_name, push_name, avatar_json)
VALUES (?1, ?2, ?3, ?4, '')
ON CONFLICT(platform, owner_id) DO UPDATE SET
    full_name = CASE WHEN excluded.full_name <> '' THEN excluded.full_name ELSE contacts.full_name END,
    push_name = CASE WHEN excluded.push_name <> '' THEN excluded.push_name ELSE contacts.push_name END
"#;

/// T-47: contact/sender avatar upsert; preserves existing names while allowing
/// explicit removal (`avatar_json = ''`).
pub(crate) const CONTACTS_AVATAR_UPSERT_SQL: &str = r#"
INSERT INTO contacts (platform, owner_id, full_name, push_name, avatar_json)
VALUES (?1, ?2, '', '', ?3)
ON CONFLICT(platform, owner_id) DO UPDATE SET
    avatar_json = excluded.avatar_json
"#;

const LOAD_CONTACTS_SQL: &str = r#"
SELECT platform, owner_id, full_name, push_name, avatar_json
FROM contacts
"#;

/// T-36: startup hydration — every stored room plus its newest message,
/// looked up by primary key (one indexed query, never a full scan).
const LOAD_ROOMS_SQL: &str = r#"
SELECT r.platform, r.room_id, r.name, r.peer_kind, r.pinned, r.archived, r.mute_until, r.unread,
       r.last_activity_ts, r.last_message_id, r.avatar_json,
       m.id, m.ts, m.is_from_me, m.sender_name, m.sender_id, m.content_json, m.status, m.media_json, m.reactions_json
FROM rooms r
LEFT JOIN messages m
  ON m.platform = r.platform AND m.room_id = r.room_id AND m.id = r.last_message_id
"#;

/// T-36: rooms that exist only in `messages` (a legacy database). One
/// windowed pass picks each room's newest message for the name, activity and
/// preview-id fields.
const BACKFILL_ROOMS_SQL: &str = r#"
WITH latest AS (
    SELECT platform, room_id, id, ts, sender_name,
           ROW_NUMBER() OVER (PARTITION BY platform, room_id ORDER BY ts DESC, id DESC) AS rn
    FROM messages
)
SELECT l.platform, l.room_id, l.sender_name, l.ts, l.id
FROM latest l
WHERE l.rn = 1
  AND NOT EXISTS (
      SELECT 1 FROM rooms r WHERE r.platform = l.platform AND r.room_id = l.room_id
  )
"#;

/// The persisted shape of one room (T-36). The batched store writer writes it
/// on every room-upsert, dialog-upsert and contact-name update; startup
/// hydration reads it back before providers connect.
#[derive(Debug, Clone)]
pub struct RoomRecord {
    pub platform: Platform,
    pub room_id: RoomId,
    pub name: String,
    pub peer_kind: PeerKind,
    pub pinned: bool,
    pub archived: bool,
    pub mute_until: Option<i64>,
    /// Server unread where the platform owns it, else the local counter.
    pub unread: u32,
    pub last_activity_ts: i64,
    pub last_message_id: Option<MessageId>,
    pub avatar: Option<AvatarRef>,
}

/// One room restored at startup: its stored row plus the room's newest
/// message (the inbox preview and first RAM window entry), if any.
#[derive(Debug, Clone)]
pub struct RestoredRoom {
    pub record: RoomRecord,
    pub latest: Option<UnifiedMessage>,
}

/// One contact/sender restored at startup from the contacts table (T-47).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoredContact {
    pub platform: Platform,
    pub owner: RoomId,
    pub full_name: Option<String>,
    pub push_name: Option<String>,
    pub avatar: Option<AvatarRef>,
}

/// Largest page the search UI may request. Mirrors `50n` in spec/LAWS.bend.
pub const SEARCH_PAGE_MAX: u32 = 50;

/// Every (platform, room id) pair the debug-only demo seed has ever produced
/// (T-26). Release builds delete exactly these cached rows once, so a
/// demo/development install never turns into fake chats in a release build.
/// Pairs, not bare ids: the same id on another platform is a different room
/// (L5) and must survive. Real provider pairs (JIDs, numeric chat ids) are
/// never in this list.
pub const DEMO_ROOMS: &[(Platform, &str)] = &[
    (Platform::Telegram, "tg-team"),
    (Platform::Telegram, "tg-rust"),
    (Platform::Telegram, "tg-mom"),
    (Platform::Telegram, "tg-trip"),
    (Platform::Telegram, "tg-design"),
    (Platform::Telegram, "tg-alerts"),
    (Platform::WhatsApp, "wa-family"),
    (Platform::WhatsApp, "wa-plans"),
    (Platform::WhatsApp, "wa-football"),
    (Platform::WhatsApp, "wa-bookclub"),
    (Platform::WhatsApp, "wa-neighbours"),
    (Platform::WhatsApp, "wa-work"),
    (Platform::Instagram, "ig-ana"),
    (Platform::Instagram, "ig-leo"),
    (Platform::Instagram, "ig-studio"),
    (Platform::Instagram, "ig-climbing"),
    (Platform::Instagram, "ig-coffee"),
    (Platform::Instagram, "ig-tattoo"),
    (Platform::Messenger, "msg-jordan"),
    (Platform::Messenger, "msg-dnd"),
    (Platform::Messenger, "msg-landlord"),
    (Platform::Messenger, "msg-gym"),
    (Platform::Messenger, "msg-music"),
    (Platform::Messenger, "msg-hostel"),
    (Platform::Slack, "sl-general"),
    (Platform::Slack, "sl-incidents"),
    (Platform::Slack, "sl-design"),
    (Platform::Slack, "sl-backend"),
    (Platform::Slack, "sl-random"),
    (Platform::Slack, "sl-release"),
];

/// Clamp a requested search page size into `1..=SEARCH_PAGE_MAX`. Mirrors
/// `search_page_size` in spec/LAWS.bend.
///
/// LAW: search_page_size_zero_is_one
/// LAW: search_page_size_keeps_small
/// LAW: search_page_size_caps
pub fn search_page_size(requested: u32) -> u32 {
    requested.clamp(1, SEARCH_PAGE_MAX)
}

/// Next offset after a page: exactly the rows returned are skipped. Mirrors
/// `search_next_offset` in spec/LAWS.bend.
///
/// LAW: search_offset_advances_by_rows
/// LAW: search_offset_starts_at_zero
pub fn search_next_offset(offset: u32, returned: u32) -> u32 {
    offset.saturating_add(returned)
}

/// One page of global search results, with the offset to ask for next.
#[derive(Debug)]
pub struct SearchPage {
    hits: Vec<UnifiedMessage>,
    next_offset: u32,
    requested: u32,
}

impl SearchPage {
    pub fn hits(&self) -> &[UnifiedMessage] {
        &self.hits
    }

    pub fn next_offset(&self) -> u32 {
        self.next_offset
    }

    /// Whether the page came back full, so another page may exist.
    pub fn has_more(&self) -> bool {
        u32::try_from(self.hits.len()).unwrap_or(u32::MAX) >= self.requested
    }
}

/// Open local cache. One connection, owned by the UI thread. T-36: the
/// batched writer has its own connection ([`open_writer`]); WAL lets both run
/// concurrently.
#[derive(Debug)]
pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self, CoreError> {
        let conn = Connection::open(path).map_err(store_err)?;
        apply_pragmas(&conn)?;
        let store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self, CoreError> {
        let conn = Connection::open_in_memory().map_err(store_err)?;
        apply_pragmas(&conn)?;
        let store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&self) -> Result<(), CoreError> {
        migrate_conn(&self.conn)
    }

    /// L2/L1 upsert. Re-applying the same message is a no-op for its identity;
    /// the SQL CASE (the `sql_status_guard` mirror) makes a stale status write a
    /// no-op too.
    ///
    /// Returns whether this created a row. SQLite is the source of truth for
    /// newness, so a redelivery of a message evicted from the RAM window still
    /// reports `false` and cannot bump unread or toast again.
    ///
    /// LAW: sql_status_guard_matches
    pub fn upsert_message(&self, message: &UnifiedMessage) -> Result<bool, CoreError> {
        let (content_json, media_json, reactions_json) = message_json(message)?;
        let is_from_me = if message.is_from_me() { 1_i64 } else { 0_i64 };
        let existed: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE platform = ?1 AND room_id = ?2 AND id = ?3)",
                params![
                    message.platform().as_str(),
                    message.room_id().as_str(),
                    message.id().as_str(),
                ],
                |row| row.get(0),
            )
            .map_err(store_err)?;
        self.conn
            .execute(
                UPSERT_SQL,
                params![
                    message.platform().as_str(),
                    message.room_id().as_str(),
                    message.id().as_str(),
                    message.timestamp(),
                    is_from_me,
                    message.sender_name().unwrap_or(""),
                    message.sender_id().map_or("", RoomId::as_str),
                    message.content().search_text(),
                    content_json,
                    message.status().as_str(),
                    media_json,
                    reactions_json,
                ],
            )
            .map_err(store_err)?;
        Ok(!existed)
    }

    /// Item 9: set or clear one emoji reaction on one stored row, through
    /// the same pure rule as the reducer (read-modify-write on the reader
    /// connection — the synchronous fallback when the writer is gone). A
    /// message outside any window still lands in SQLite. Returns whether the
    /// row existed.
    pub fn toggle_reaction(
        &self,
        platform: Platform,
        room_id: &RoomId,
        message_id: &MessageId,
        emoji: &str,
        present: bool,
    ) -> Result<bool, CoreError> {
        let current: Option<String> = self
            .conn
            .query_row(
                "SELECT reactions_json FROM messages WHERE platform = ?1 AND room_id = ?2 AND id = ?3",
                params![
                    platform.as_str(),
                    room_id.as_str(),
                    message_id.as_str(),
                ],
                |row| row.get(0),
            )
            .optional()
            .map_err(store_err)?;
        let Some(current) = current else {
            return Ok(false);
        };
        let updated = toggle_reactions_json(&current, emoji, present)?;
        self.conn
            .execute(
                "UPDATE messages SET reactions_json = ?4 WHERE platform = ?1 AND room_id = ?2 AND id = ?3",
                params![
                    platform.as_str(),
                    room_id.as_str(),
                    message_id.as_str(),
                    updated,
                ],
            )
            .map_err(store_err)?;
        Ok(true)
    }

    /// Counts cached rows for one platform. Used by the T-33 missed-history
    /// check: a linked WhatsApp device with almost no rows shows a clear
    /// "Re-link to import history" state instead of "Up to date".
    pub fn count_messages(&self, platform: Platform) -> Result<u32, CoreError> {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE platform = ?1",
                params![platform.as_str()],
                |row| row.get::<_, u32>(0),
            )
            .map_err(store_err)
    }

    /// Deletes every cached row for one platform in one transaction. The
    /// `messages_ad` trigger removes the matching FTS rows, so search cannot
    /// return a purged message either. Other platforms are untouched (L5).
    /// The platform's rooms go with it (T-36).
    ///
    /// LAW: store_purge_clears_target
    /// LAW: store_purge_keeps_other
    pub fn purge_platform(&self, platform: Platform) -> Result<usize, CoreError> {
        let tx = self.conn.unchecked_transaction().map_err(store_err)?;
        let removed = tx
            .execute(
                "DELETE FROM messages WHERE platform = ?1",
                params![platform.as_str()],
            )
            .map_err(store_err)?;
        tx.execute(
            "DELETE FROM rooms WHERE platform = ?1",
            params![platform.as_str()],
        )
        .map_err(store_err)?;
        tx.execute(
            "DELETE FROM contacts WHERE platform = ?1",
            params![platform.as_str()],
        )
        .map_err(store_err)?;
        tx.commit().map_err(store_err)?;
        Ok(removed)
    }

    /// Deletes cached messages for the exact (platform, room id) demo pairs,
    /// in one transaction (the delete trigger clears FTS too). A bare room id
    /// never selects rows: the same id on another platform is a different room
    /// (L5). Real provider pairs cannot match.
    ///
    /// LAW: seed_cleanup_clears_demo
    /// LAW: seed_cleanup_keeps_real
    /// LAW: seed_cleanup_keeps_same_id_other_platform
    pub fn purge_demo_rows(&self) -> Result<usize, CoreError> {
        let tx = self.conn.unchecked_transaction().map_err(store_err)?;
        let mut removed = 0_usize;
        for (platform, room_id) in DEMO_ROOMS {
            removed = removed.saturating_add(
                tx.execute(
                    "DELETE FROM messages WHERE platform = ?1 AND room_id = ?2",
                    params![platform.as_str(), room_id],
                )
                .map_err(store_err)?,
            );
        }
        tx.commit().map_err(store_err)?;
        Ok(removed)
    }

    /// Writes one room row through the reader connection (T-36): the
    /// synchronous fallback when the writer queue is full. Same upsert as the
    /// batched writer's, so both write byte-identical rows.
    pub fn upsert_room(&self, record: &RoomRecord) -> Result<(), CoreError> {
        let (
            platform,
            room_id,
            name,
            peer_kind,
            pinned,
            archived,
            mute_until,
            unread,
            last_activity_ts,
            last_message_id,
            avatar_json,
        ) = room_bind(record)?;
        self.conn
            .execute(
                ROOMS_UPSERT_SQL,
                params![
                    platform,
                    room_id,
                    name,
                    peer_kind,
                    pinned,
                    archived,
                    mute_until,
                    unread,
                    last_activity_ts,
                    last_message_id,
                    avatar_json,
                ],
            )
            .map_err(store_err)?;
        Ok(())
    }

    /// T-47: writes one contact/sender name record through the reader
    /// connection (synchronous fallback).
    pub fn upsert_contact(
        &self,
        platform: Platform,
        owner: &RoomId,
        full_name: Option<&str>,
        push_name: Option<&str>,
    ) -> Result<(), CoreError> {
        self.conn
            .execute(
                CONTACTS_NAME_UPSERT_SQL,
                params![
                    platform.as_str(),
                    owner.as_str(),
                    full_name.unwrap_or(""),
                    push_name.unwrap_or(""),
                ],
            )
            .map_err(store_err)?;
        Ok(())
    }

    /// T-47: writes one contact/sender avatar record through the reader
    /// connection (synchronous fallback).
    pub fn upsert_avatar(
        &self,
        platform: Platform,
        owner: &RoomId,
        avatar: Option<&AvatarRef>,
    ) -> Result<(), CoreError> {
        let json = avatar_json(avatar)?;
        self.conn
            .execute(
                CONTACTS_AVATAR_UPSERT_SQL,
                params![platform.as_str(), owner.as_str(), json],
            )
            .map_err(store_err)?;
        Ok(())
    }

    /// T-47: startup hydration — every stored contact/sender name and avatar.
    pub fn load_contacts(&self) -> Result<Vec<RestoredContact>, CoreError> {
        let mut statement = self
            .conn
            .prepare(LOAD_CONTACTS_SQL)
            .map_err(store_err)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })
            .map_err(store_err)?;
        let mut out = Vec::new();
        for row in rows {
            let (platform, owner_id, full_name, push_name, avatar_raw) = row.map_err(store_err)?;
            let Some(platform) = Platform::parse(&platform) else {
                continue;
            };
            let avatar = if avatar_raw.is_empty() {
                None
            } else {
                Some(
                    serde_json::from_str::<AvatarRef>(&avatar_raw)
                        .map_err(|error| CoreError::Json(error.to_string()))?,
                )
            };
            out.push(RestoredContact {
                platform,
                owner: RoomId::new(owner_id),
                full_name: (!full_name.is_empty()).then_some(full_name),
                push_name: (!push_name.is_empty()).then_some(push_name),
                avatar,
            });
        }
        Ok(out)
    }

    /// Backfills rooms that exist only in `messages` (T-36): every open runs
    /// the query — the per-room `NOT EXISTS` makes it idempotent, so a full
    /// table inserts nothing and a partial table fills its gaps. Names are
    /// resolved by [`backfill_name`].
    pub fn backfill_rooms(&self) -> Result<usize, CoreError> {
        let mut statement = self
            .conn
            .prepare(BACKFILL_ROOMS_SQL)
            .map_err(store_err)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })
            .map_err(store_err)?;
        let mut inserted = 0_usize;
        for row in rows {
            let (platform, room_id, last_sender, last_ts, last_id) = row.map_err(store_err)?;
            let Some(platform) = Platform::parse(&platform) else {
                continue;
            };
            let record = RoomRecord {
                platform,
                room_id: RoomId::new(room_id.clone()),
                name: backfill_name(None, last_sender.as_deref(), &room_id),
                peer_kind: PeerKind::User,
                pinned: false,
                archived: false,
                mute_until: None,
                unread: 0,
                last_activity_ts: last_ts,
                last_message_id: Some(MessageId::new(last_id)),
                avatar: None,
            };
            self.upsert_room(&record)?;
            inserted = inserted.saturating_add(1);
        }
        Ok(inserted)
    }

    /// Startup hydration (T-36): every stored room plus its newest message,
    /// one indexed query. Empty before the first room is stored.
    pub fn load_rooms(&self) -> Result<Vec<RestoredRoom>, CoreError> {
        let mut statement = self
            .conn
            .prepare(LOAD_ROOMS_SQL)
            .map_err(store_err)?;
        let rows = statement
            .query_map([], read_raw_room)
            .map_err(store_err)?;
        let raw = rows
            .collect::<rusqlite::Result<Vec<RawRoomRow>>>()
            .map_err(store_err)?;
        raw.into_iter().map(RawRoomRow::into_restored).collect()
    }

    /// L1: advance one stored row's status through the same monotonic CASE as
    /// the upsert. A status event for a message outside the RAM window still
    /// lands in SQLite.
    ///
    /// LAW: sql_status_advance_matches
    pub fn advance_status(
        &self,
        platform: Platform,
        room_id: &RoomId,
        message_id: &MessageId,
        next: MessageStatus,
    ) -> Result<(), CoreError> {
        self.conn
            .execute(
                STATUS_SQL,
                params![
                    platform.as_str(),
                    room_id.as_str(),
                    message_id.as_str(),
                    next.as_str(),
                ],
            )
            .map_err(store_err)?;
        Ok(())
    }

    /// T-29: the ack replace in SQLite: insert the server row under the same
    /// status guard as [`Store::upsert_message`] (a re-delivered server row
    /// with the same key keeps its stored status unless it was Failed), then
    /// delete the local row it replaces. One call, no duplicate rows.
    ///
    /// Returns whether the server row was newly inserted.
    pub fn acknowledge(
        &self,
        platform: Platform,
        room_id: &RoomId,
        local_id: &MessageId,
        server: &UnifiedMessage,
    ) -> Result<bool, CoreError> {
        let inserted = self.upsert_message(server)?;
        self.conn
            .execute(
                "DELETE FROM messages WHERE platform = ?1 AND room_id = ?2 AND id = ?3",
                params![platform.as_str(), room_id.as_str(), local_id.as_str()],
            )
            .map_err(store_err)?;
        Ok(inserted)
    }

    /// T-29: retry write: a Failed row goes back to Sending; any other stored
    /// status survives (the SQL mirror of `retry_send` / `send_row_replace`).
    pub fn retry_status(
        &self,
        platform: Platform,
        room_id: &RoomId,
        message_id: &MessageId,
    ) -> Result<(), CoreError> {
        self.conn
            .execute(
                r#"
UPDATE messages SET status = CASE status
    WHEN 'failed' THEN 'sending'
    ELSE status
END
WHERE platform = ?1 AND room_id = ?2 AND id = ?3
"#,
                params![
                    platform.as_str(),
                    room_id.as_str(),
                    message_id.as_str(),
                ],
            )
            .map_err(store_err)?;
        Ok(())
    }

    /// T-29 review round 2: whether SQLite already holds this message id (in
    /// any room). The UI checks a freshly generated local id against it before
    /// use, so a collision regenerates instead of overwriting.
    pub fn has_message_id(&self, id: &MessageId) -> Result<bool, CoreError> {
        let held: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE id = ?1)",
                params![id.as_str()],
                |row| row.get(0),
            )
            .map_err(store_err)?;
        Ok(held)
    }

    /// T-29 review round 2: every file path a persisted row references, for
    /// the startup paste sweep: a paste temp file no row references is a
    /// leftover from an older session.
    pub fn stored_file_paths(&self) -> Result<Vec<String>, CoreError> {
        let mut statement = self
            .conn
            .prepare("SELECT content_json FROM messages")
            .map_err(store_err)?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(store_err)?;
        let mut paths = Vec::new();
        for row in rows {
            let content_json = row.map_err(store_err)?;
            if let Ok(MessageContent::File {
                path: Some(path), ..
            }) = serde_json::from_str::<MessageContent>(&content_json)
            {
                paths.push(path);
            }
        }
        Ok(paths)
    }

    /// T-29 review round 2: delete one stored row (the discarded failed send).
    pub fn delete_message(
        &self,
        platform: Platform,
        room_id: &RoomId,
        message_id: &MessageId,
    ) -> Result<(), CoreError> {
        self.conn
            .execute(
                "DELETE FROM messages WHERE platform = ?1 AND room_id = ?2 AND id = ?3",
                params![platform.as_str(), room_id.as_str(), message_id.as_str()],
            )
            .map_err(store_err)?;
        Ok(())
    }

    /// T-29 review: the launch sweep. A Sending row restored from a crash was
    /// never acked, so once at startup it becomes Failed; every settled status
    /// survives. The SQL CASE mirrors `send_restored_settle` in
    /// `spec/LAWS.bend`. Returns how many rows it swept (SQLite counts every
    /// matched row, settled or not).
    ///
    /// LAW: send_restored_sending_fails
    /// LAW: send_restored_settled_kept
    pub fn fail_restored_sending(&self) -> Result<usize, CoreError> {
        self.conn
            .execute(
                "UPDATE messages SET status = CASE status \
                 WHEN 'sending' THEN 'failed' ELSE status END",
                [],
            )
            .map_err(store_err)
    }

    /// Number of rows for one platform room. Used by the store smoke check.
    pub fn message_count(&self, platform: Platform, room_id: &RoomId) -> Result<u32, CoreError> {
        let count: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE platform = ?1 AND room_id = ?2",
                params![platform.as_str(), room_id.as_str()],
                |row| row.get(0),
            )
            .map_err(store_err)?;
        u32::try_from(count).map_err(|error| CoreError::Store(error.to_string()))
    }

    /// Windowed history: newest `limit` messages strictly before `before`,
    /// returned oldest-first for direct rendering.
    pub fn page_before(
        &self,
        platform: Platform,
        room_id: &RoomId,
        before: Option<(i64, &MessageId)>,
        limit: u32,
    ) -> Result<Vec<UnifiedMessage>, CoreError> {
        let mut messages = if let Some((timestamp, message_id)) = before {
            let mut statement = self.conn.prepare(BEFORE_SQL).map_err(store_err)?;
            let rows = statement
                .query_map(
                    params![
                        platform.as_str(),
                        room_id.as_str(),
                        timestamp,
                        message_id.as_str(),
                        limit
                    ],
                    read_stored,
                )
                .map_err(store_err)?;
            let stored = rows
                .collect::<rusqlite::Result<Vec<StoredRow>>>()
                .map_err(store_err)?;
            decode_rows(stored)?
        } else {
            let mut statement = self.conn.prepare(LATEST_SQL).map_err(store_err)?;
            let rows = statement
                .query_map(
                    params![platform.as_str(), room_id.as_str(), limit],
                    read_stored,
                )
                .map_err(store_err)?;
            let stored = rows
                .collect::<rusqlite::Result<Vec<StoredRow>>>()
                .map_err(store_err)?;
            decode_rows(stored)?
        };
        messages.reverse();
        Ok(messages)
    }

    /// Window starting strictly after `after`, oldest-first. Downward paging.
    pub fn page_after(
        &self,
        platform: Platform,
        room_id: &RoomId,
        after: (i64, &MessageId),
        limit: u32,
    ) -> Result<Vec<UnifiedMessage>, CoreError> {
        let (timestamp, message_id) = after;
        let mut statement = self.conn.prepare(AFTER_SQL).map_err(store_err)?;
        let rows = statement
            .query_map(
                params![
                    platform.as_str(),
                    room_id.as_str(),
                    timestamp,
                    message_id.as_str(),
                    limit
                ],
                read_stored,
            )
            .map_err(store_err)?;
        let stored = rows
            .collect::<rusqlite::Result<Vec<StoredRow>>>()
            .map_err(store_err)?;
        decode_rows(stored)
    }

    /// Whether SQLite holds a row newer than `newest`. Exactly the AtLatest
    /// condition for the RAM window.
    pub fn has_newer(
        &self,
        platform: Platform,
        room_id: &RoomId,
        newest: (i64, &MessageId),
    ) -> Result<bool, CoreError> {
        let (timestamp, message_id) = newest;
        self.conn
            .query_row(
                r#"SELECT EXISTS(
                    SELECT 1 FROM messages
                    WHERE platform = ?1 AND room_id = ?2
                      AND (ts > ?3 OR (ts = ?3 AND id > ?4))
                )"#,
                params![
                    platform.as_str(),
                    room_id.as_str(),
                    timestamp,
                    message_id.as_str()
                ],
                |row| row.get(0),
            )
            .map_err(store_err)
    }

    /// Window ending at `at` (inclusive), oldest-first. Used when a search hit
    /// is older than the RAM window: load the page that contains it, then
    /// scroll to the hit. Same order contract as [`Store::page_before`].
    pub fn page_at(
        &self,
        platform: Platform,
        room_id: &RoomId,
        at: (i64, &MessageId),
        limit: u32,
    ) -> Result<Vec<UnifiedMessage>, CoreError> {
        let (timestamp, message_id) = at;
        let mut statement = self.conn.prepare(AT_SQL).map_err(store_err)?;
        let rows = statement
            .query_map(
                params![
                    platform.as_str(),
                    room_id.as_str(),
                    timestamp,
                    message_id.as_str(),
                    limit
                ],
                read_stored,
            )
            .map_err(store_err)?;
        let stored = rows
            .collect::<rusqlite::Result<Vec<StoredRow>>>()
            .map_err(store_err)?;
        let mut messages = decode_rows(stored)?;
        messages.reverse();
        Ok(messages)
    }

    /// One page of global FTS5 search over text bodies, ordered newest first.
    ///
    /// The page size is clamped by `search_page_size`, and the returned
    /// `next_offset` is computed by `search_next_offset`, so a caller can page
    /// without following SQL's own arithmetic.
    pub fn search_page(
        &self,
        query: &str,
        offset: u32,
        limit: u32,
    ) -> Result<SearchPage, CoreError> {
        let requested = search_page_size(limit);
        let query = sanitize_fts_query(query);
        if query.is_empty() {
            return Ok(SearchPage {
                hits: Vec::new(),
                next_offset: search_next_offset(offset, 0),
                requested,
            });
        }
        let mut statement = self.conn.prepare(SEARCH_SQL).map_err(store_err)?;
        let rows = statement
            .query_map(params![query, requested, offset], read_stored)
            .map_err(store_err)?;
        let stored = rows
            .collect::<rusqlite::Result<Vec<StoredRow>>>()
            .map_err(store_err)?;
        let hits = decode_rows(stored)?;
        let returned = u32::try_from(hits.len()).unwrap_or(u32::MAX);
        Ok(SearchPage {
            hits,
            next_offset: search_next_offset(offset, returned),
            requested,
        })
    }
}

pub(crate) fn store_err(error: rusqlite::Error) -> CoreError {
    CoreError::Store(error.to_string())
}

/// T-36: WAL + synchronous=NORMAL + busy_timeout on every connection. The
/// per-message rollback-journal fsync froze the UI during a large import;
/// WAL lets the writer commit while readers keep paging.
fn apply_pragmas(conn: &Connection) -> Result<(), CoreError> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA busy_timeout = 5000;",
    )
    .map_err(store_err)
}

/// Opens the writer thread's own connection to the same database (T-36):
/// schema + pragmas, no reader state. [`crate::writer::StoreWriter`] owns it
/// from then on. The reader opens (and migrates) first.
pub fn open_writer(path: impl AsRef<std::path::Path>) -> Result<Connection, CoreError> {
    let conn = Connection::open(path).map_err(store_err)?;
    apply_pragmas(&conn)?;
    migrate_conn(&conn)?;
    Ok(conn)
}

fn migrate_conn(conn: &Connection) -> Result<(), CoreError> {
    conn.execute_batch(SCHEMA).map_err(store_err)?;
    // Existing installs predate sender names; add the column once.
    if !has_column(conn, "messages", "sender_name")? {
        conn.execute(
            "ALTER TABLE messages ADD COLUMN sender_name TEXT NOT NULL DEFAULT ''",
            [],
        )
        .map_err(store_err)?;
    }
    if !has_column(conn, "messages", "sender_id")? {
        conn.execute(
            "ALTER TABLE messages ADD COLUMN sender_id TEXT NOT NULL DEFAULT ''",
            [],
        )
        .map_err(store_err)?;
    }
    if !has_column(conn, "messages", "media_json")? {
        conn.execute(
            "ALTER TABLE messages ADD COLUMN media_json TEXT NOT NULL DEFAULT ''",
            [],
        )
        .map_err(store_err)?;
    }
    // Item 9: reactions persist with the row; existing installs gain the
    // column once.
    if !has_column(conn, "messages", "reactions_json")? {
        conn.execute(
            "ALTER TABLE messages ADD COLUMN reactions_json TEXT NOT NULL DEFAULT ''",
            [],
        )
        .map_err(store_err)?;
    }
    if !has_column(conn, "rooms", "avatar_json")? {
        conn.execute(
            "ALTER TABLE rooms ADD COLUMN avatar_json TEXT NOT NULL DEFAULT ''",
            [],
        )
        .map_err(store_err)?;
    }
    Ok(())
}

fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, CoreError> {
    let mut statement = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(store_err)?;
    let names = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(store_err)?;
    for name in names {
        if name.map_err(store_err)? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Serializes a message's content, media and reactions for storage. The
/// synchronous path and the batched writer share it, so both write
/// byte-identical rows.
pub(crate) fn message_json(message: &UnifiedMessage) -> Result<(String, String, String), CoreError> {
    let content_json = serde_json::to_string(message.content())
        .map_err(|error| CoreError::Json(error.to_string()))?;
    let media_json = match message.media() {
        Some(media) => {
            serde_json::to_string(media).map_err(|error| CoreError::Json(error.to_string()))?
        }
        None => String::new(),
    };
    let reactions_json = reactions_json(message.reactions())?;
    Ok((content_json, media_json, reactions_json))
}

/// Item 9: the reactions column encoder/decoder. An empty set stores as `''`
/// (the DEFAULT), so old rows and empty rows are byte-identical.
pub(crate) fn reactions_json(reactions: &[String]) -> Result<String, CoreError> {
    if reactions.is_empty() {
        return Ok(String::new());
    }
    serde_json::to_string(reactions).map_err(|error| CoreError::Json(error.to_string()))
}

pub(crate) fn parse_reactions_json(raw: &str) -> Result<Vec<String>, CoreError> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(raw).map_err(|error| CoreError::Json(error.to_string()))
}

/// Item 9: the read-modify-write both the synchronous store path and the
/// batched writer apply: parse the stored set, run the pure `apply_reaction`
/// rule, serialize. One rule, two writers.
pub(crate) fn toggle_reactions_json(
    current: &str,
    emoji: &str,
    present: bool,
) -> Result<String, CoreError> {
    let parsed = parse_reactions_json(current)?;
    let next = crate::model::apply_reaction(&parsed, emoji, present);
    reactions_json(&next)
}

pub(crate) fn avatar_json(avatar: Option<&AvatarRef>) -> Result<String, CoreError> {
    match avatar {
        Some(avatar) => serde_json::to_string(avatar).map_err(|error| CoreError::Json(error.to_string())),
        None => Ok(String::new()),
    }
}

/// The ROOMS_UPSERT_SQL parameter tuple, shared by the batched writer and the
/// synchronous fallback.
#[allow(clippy::type_complexity)]
pub(crate) fn room_bind(
    record: &RoomRecord,
) -> Result<
    (
        String,
        String,
        String,
        String,
        i64,
        i64,
        i64,
        u32,
        i64,
        String,
        String,
    ),
    CoreError,
> {
    Ok((
        record.platform.as_str().to_owned(),
        record.room_id.as_str().to_owned(),
        record.name.clone(),
        record.peer_kind.as_str().to_owned(),
        i64::from(record.pinned),
        i64::from(record.archived),
        record.mute_until.unwrap_or(0),
        record.unread,
        record.last_activity_ts,
        record
            .last_message_id
            .as_ref()
            .map_or_else(String::new, |id| id.as_str().to_owned()),
        avatar_json(record.avatar.as_ref())?,
    ))
}

/// Name resolution for a backfilled room (T-36): the stored contact/push name
/// when there is one, else the room's last sender name, else the room id.
/// Mirrors `backfill_resolve` in spec/LAWS.bend.
///
/// LAW: rooms_backfill_from_messages
pub fn backfill_name(contact: Option<&str>, last_sender: Option<&str>, room_id: &str) -> String {
    crate::state::preferred_name(contact, last_sender, room_id)
}

/// Turn free text into FTS5 terms: split on punctuation, quote each token so
/// user input can never be read as a column filter or operator. An all-punctuation
/// query becomes empty and yields no rows instead of an SQL error.
fn sanitize_fts_query(query: &str) -> String {
    let mut out = String::new();
    for token in query.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
        if token.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push('"');
        out.push_str(token);
        out.push('"');
    }
    out
}

#[derive(Debug)]
struct StoredRow {
    platform: String,
    room_id: String,
    id: String,
    timestamp: i64,
    is_from_me: bool,
    sender_name: String,
    sender_id: String,
    content_json: String,
    status: String,
    media_json: String,
    reactions_json: String,
}

fn read_stored(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredRow> {
    Ok(StoredRow {
        platform: row.get(0)?,
        room_id: row.get(1)?,
        id: row.get(2)?,
        timestamp: row.get(3)?,
        is_from_me: row.get::<_, i64>(4)? != 0,
        sender_name: row.get(5)?,
        sender_id: row.get(6)?,
        content_json: row.get(7)?,
        status: row.get(8)?,
        media_json: row.get(9)?,
        reactions_json: row.get(10)?,
    })
}

fn decode_rows(stored: Vec<StoredRow>) -> Result<Vec<UnifiedMessage>, CoreError> {
    stored.into_iter().map(StoredRow::into_message).collect()
}

impl StoredRow {
    fn into_message(self) -> Result<UnifiedMessage, CoreError> {
        let platform = Platform::parse(&self.platform)
            .ok_or_else(|| CoreError::UnknownPlatform(self.platform.clone()))?;
        let status = MessageStatus::parse(&self.status)
            .ok_or_else(|| CoreError::UnknownStatus(self.status.clone()))?;
        let content: MessageContent = serde_json::from_str(&self.content_json)
            .map_err(|error| CoreError::Json(error.to_string()))?;
        let sender_name = if self.sender_name.is_empty() {
            None
        } else {
            Some(self.sender_name)
        };
        let sender_id = if self.sender_id.is_empty() {
            None
        } else {
            Some(RoomId::new(self.sender_id))
        };
        let media = if self.media_json.is_empty() {
            None
        } else {
            Some(
                serde_json::from_str(&self.media_json)
                    .map_err(|error| CoreError::Json(error.to_string()))?,
            )
        };
        let reactions = parse_reactions_json(&self.reactions_json)?;
        Ok(UnifiedMessage::restore(
            platform,
            RoomId::new(self.room_id),
            MessageId::new(self.id),
            self.timestamp,
            self.is_from_me,
            sender_name,
            sender_id,
            content,
            status,
            media,
            reactions,
        ))
    }
}

/// T-36: one raw `load_rooms` row — the stored room fields plus the room's
/// newest message columns (all `None` when the join finds no message).
#[derive(Debug)]
struct RawRoomRow {
    platform: String,
    room_id: String,
    name: String,
    peer_kind: String,
    pinned: bool,
    archived: bool,
    mute_until: i64,
    unread: u32,
    last_activity_ts: i64,
    last_message_id: String,
    avatar_json: String,
    message_id: Option<String>,
    message_ts: Option<i64>,
    message_from_me: Option<i64>,
    message_sender: Option<String>,
    message_sender_id: Option<String>,
    message_content: Option<String>,
    message_status: Option<String>,
    message_media: Option<String>,
    message_reactions: Option<String>,
}

fn read_raw_room(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawRoomRow> {
    Ok(RawRoomRow {
        platform: row.get(0)?,
        room_id: row.get(1)?,
        name: row.get(2)?,
        peer_kind: row.get(3)?,
        pinned: row.get(4)?,
        archived: row.get(5)?,
        mute_until: row.get(6)?,
        unread: row.get(7)?,
        last_activity_ts: row.get(8)?,
        last_message_id: row.get(9)?,
        avatar_json: row.get(10)?,
        message_id: row.get(11)?,
        message_ts: row.get(12)?,
        message_from_me: row.get(13)?,
        message_sender: row.get(14)?,
        message_sender_id: row.get(15)?,
        message_content: row.get(16)?,
        message_status: row.get(17)?,
        message_media: row.get(18)?,
        message_reactions: row.get(19)?,
    })
}

impl RawRoomRow {
    fn into_restored(self) -> Result<RestoredRoom, CoreError> {
        let platform = Platform::parse(&self.platform)
            .ok_or_else(|| CoreError::UnknownPlatform(self.platform.clone()))?;
        let peer_kind = PeerKind::parse(&self.peer_kind).ok_or_else(|| {
            CoreError::Store(format!("unknown peer kind in storage: {}", self.peer_kind))
        })?;
        let avatar = if self.avatar_json.is_empty() {
            None
        } else {
            Some(
                serde_json::from_str::<AvatarRef>(&self.avatar_json)
                    .map_err(|error| CoreError::Json(error.to_string()))?,
            )
        };
        let record = RoomRecord {
            platform,
            room_id: RoomId::new(self.room_id.clone()),
            name: self.name,
            peer_kind,
            pinned: self.pinned,
            archived: self.archived,
            mute_until: (self.mute_until > 0).then_some(self.mute_until),
            unread: self.unread,
            last_activity_ts: self.last_activity_ts,
            last_message_id: (!self.last_message_id.is_empty())
                .then(|| MessageId::new(self.last_message_id.clone())),
            avatar,
        };
        let latest = match (
            self.message_id,
            self.message_ts,
            self.message_from_me,
            self.message_sender,
            self.message_sender_id,
            self.message_content,
            self.message_status,
            self.message_media,
            self.message_reactions,
        ) {
            (
                Some(id),
                Some(timestamp),
                Some(from_me),
                Some(sender_name),
                Some(sender_id),
                Some(content_json),
                Some(status),
                Some(media_json),
                Some(reactions_json),
            ) => Some(
                StoredRow {
                    platform: self.platform,
                    room_id: self.room_id,
                    id,
                    timestamp,
                    is_from_me: from_me != 0,
                    sender_name,
                    sender_id,
                    content_json,
                    status,
                    media_json,
                    reactions_json,
                }
                .into_message()?,
            ),
            // No join match: the room has no stored message yet.
            _ => None,
        };
        Ok(RestoredRoom { record, latest })
    }
}
