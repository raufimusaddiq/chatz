//! SQLite cache and source of truth for older history.
//!
//! L2 is reinforced by `PRIMARY KEY (platform, room_id, id)` plus an
//! `ON CONFLICT DO UPDATE`. L1 is enforced in SQL by mirroring
//! `transition_status` exactly: Read and Failed never change, Failed is only
//! accepted from Sending, and everything else moves forward only. FTS5 indexes
//! text bodies.

use rusqlite::{Connection, params};

use crate::model::{MessageContent, MessageId, MessageStatus, Platform, RoomId, UnifiedMessage};
use crate::provider::CoreError;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS messages (
    platform TEXT NOT NULL,
    room_id TEXT NOT NULL,
    id TEXT NOT NULL,
    ts INTEGER NOT NULL,
    is_from_me INTEGER NOT NULL,
    sender_name TEXT NOT NULL DEFAULT '',
    body TEXT NOT NULL DEFAULT '',
    content_json TEXT NOT NULL,
    status TEXT NOT NULL,
    media_json TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (platform, room_id, id)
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
const UPSERT_SQL: &str = r#"
INSERT INTO messages (platform, room_id, id, ts, is_from_me, sender_name, body, content_json, status, media_json)
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
ON CONFLICT(platform, room_id, id) DO UPDATE SET
    ts = excluded.ts,
    is_from_me = excluded.is_from_me,
    sender_name = CASE
        WHEN excluded.sender_name = '' THEN messages.sender_name
        ELSE excluded.sender_name
    END,
    body = excluded.body,
    content_json = excluded.content_json,
    media_json = CASE
        WHEN excluded.media_json = '' THEN messages.media_json
        ELSE excluded.media_json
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

const STATUS_SQL: &str = r#"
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
SELECT platform, room_id, id, ts, is_from_me, sender_name, content_json, status, media_json
FROM messages
WHERE platform = ?1 AND room_id = ?2
ORDER BY ts DESC, id DESC
LIMIT ?3
"#;

const BEFORE_SQL: &str = r#"
SELECT platform, room_id, id, ts, is_from_me, sender_name, content_json, status, media_json
FROM messages
WHERE platform = ?1 AND room_id = ?2
  AND (ts < ?3 OR (ts = ?3 AND id < ?4))
ORDER BY ts DESC, id DESC
LIMIT ?5
"#;

const AFTER_SQL: &str = r#"
SELECT platform, room_id, id, ts, is_from_me, sender_name, content_json, status, media_json
FROM messages
WHERE platform = ?1 AND room_id = ?2
  AND (ts > ?3 OR (ts = ?3 AND id > ?4))
ORDER BY ts ASC, id ASC
LIMIT ?5
"#;

const AT_SQL: &str = r#"
SELECT platform, room_id, id, ts, is_from_me, sender_name, content_json, status, media_json
FROM messages
WHERE platform = ?1 AND room_id = ?2
  AND (ts < ?3 OR (ts = ?3 AND id <= ?4))
ORDER BY ts DESC, id DESC
LIMIT ?5
"#;

const SEARCH_SQL: &str = r#"
SELECT m.platform, m.room_id, m.id, m.ts, m.is_from_me, m.sender_name, m.content_json, m.status, m.media_json
FROM messages_fts
JOIN messages m ON m.rowid = messages_fts.rowid
WHERE messages_fts MATCH ?1
ORDER BY m.ts DESC, m.id DESC
LIMIT ?2 OFFSET ?3
"#;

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

/// Open local cache. One connection, owned by the UI thread.
#[derive(Debug)]
pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self, CoreError> {
        let conn = Connection::open(path).map_err(store_err)?;
        let store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self, CoreError> {
        let conn = Connection::open_in_memory().map_err(store_err)?;
        let store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&self) -> Result<(), CoreError> {
        self.conn.execute_batch(SCHEMA).map_err(store_err)?;
        // Existing installs predate sender names; add the column once.
        if !self.has_column("messages", "sender_name")? {
            self.conn
                .execute(
                    "ALTER TABLE messages ADD COLUMN sender_name TEXT NOT NULL DEFAULT ''",
                    [],
                )
                .map_err(store_err)?;
        }
        if !self.has_column("messages", "media_json")? {
            self.conn
                .execute(
                    "ALTER TABLE messages ADD COLUMN media_json TEXT NOT NULL DEFAULT ''",
                    [],
                )
                .map_err(store_err)?;
        }
        Ok(())
    }

    fn has_column(&self, table: &str, column: &str) -> Result<bool, CoreError> {
        let mut statement = self
            .conn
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
        let content_json = serde_json::to_string(message.content())
            .map_err(|error| CoreError::Json(error.to_string()))?;
        let media_json = match message.media() {
            Some(media) => {
                serde_json::to_string(media).map_err(|error| CoreError::Json(error.to_string()))?
            }
            None => String::new(),
        };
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
                    message.content().search_text(),
                    content_json,
                    message.status().as_str(),
                    media_json,
                ],
            )
            .map_err(store_err)?;
        Ok(!existed)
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

fn store_err(error: rusqlite::Error) -> CoreError {
    CoreError::Store(error.to_string())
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
    content_json: String,
    status: String,
    media_json: String,
}

fn read_stored(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredRow> {
    Ok(StoredRow {
        platform: row.get(0)?,
        room_id: row.get(1)?,
        id: row.get(2)?,
        timestamp: row.get(3)?,
        is_from_me: row.get::<_, i64>(4)? != 0,
        sender_name: row.get(5)?,
        content_json: row.get(6)?,
        status: row.get(7)?,
        media_json: row.get(8)?,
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
        let media = if self.media_json.is_empty() {
            None
        } else {
            Some(
                serde_json::from_str(&self.media_json)
                    .map_err(|error| CoreError::Json(error.to_string()))?,
            )
        };
        Ok(UnifiedMessage::restore(
            platform,
            RoomId::new(self.room_id),
            MessageId::new(self.id),
            self.timestamp,
            self.is_from_me,
            sender_name,
            content,
            status,
            media,
        ))
    }
}
