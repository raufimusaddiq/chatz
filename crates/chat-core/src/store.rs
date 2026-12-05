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
    body TEXT NOT NULL DEFAULT '',
    content_json TEXT NOT NULL,
    status TEXT NOT NULL,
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
INSERT INTO messages (platform, room_id, id, ts, is_from_me, body, content_json, status)
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
ON CONFLICT(platform, room_id, id) DO UPDATE SET
    ts = excluded.ts,
    is_from_me = excluded.is_from_me,
    body = excluded.body,
    content_json = excluded.content_json,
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

const LATEST_SQL: &str = r#"
SELECT platform, room_id, id, ts, is_from_me, content_json, status
FROM messages
WHERE platform = ?1 AND room_id = ?2
ORDER BY ts DESC, id DESC
LIMIT ?3
"#;

const BEFORE_SQL: &str = r#"
SELECT platform, room_id, id, ts, is_from_me, content_json, status
FROM messages
WHERE platform = ?1 AND room_id = ?2
  AND (ts < ?3 OR (ts = ?3 AND id < ?4))
ORDER BY ts DESC, id DESC
LIMIT ?5
"#;

const SEARCH_SQL: &str = r#"
SELECT m.platform, m.room_id, m.id, m.ts, m.is_from_me, m.content_json, m.status
FROM messages_fts
JOIN messages m ON m.rowid = messages_fts.rowid
WHERE messages_fts MATCH ?1
ORDER BY m.ts DESC, m.id DESC
LIMIT ?2
"#;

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
        self.conn.execute_batch(SCHEMA).map_err(store_err)
    }

    /// L2/L1 upsert. Re-applying the same message is a no-op for its identity;
    /// the SQL CASE (the `sql_status_guard` mirror) makes a stale status write a
    /// no-op too.
    ///
    /// LAW: sql_status_guard_matches
    pub fn upsert_message(&self, message: &UnifiedMessage) -> Result<(), CoreError> {
        let content_json = serde_json::to_string(message.content())
            .map_err(|error| CoreError::Json(error.to_string()))?;
        let is_from_me = if message.is_from_me() { 1_i64 } else { 0_i64 };
        self.conn
            .execute(
                UPSERT_SQL,
                params![
                    message.platform().as_str(),
                    message.room_id().as_str(),
                    message.id().as_str(),
                    message.timestamp(),
                    is_from_me,
                    message.content().search_text(),
                    content_json,
                    message.status().as_str(),
                ],
            )
            .map_err(store_err)?;
        Ok(())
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

    /// Global FTS5 search over text bodies.
    pub fn search(&self, query: &str, limit: u32) -> Result<Vec<UnifiedMessage>, CoreError> {
        let mut statement = self.conn.prepare(SEARCH_SQL).map_err(store_err)?;
        let rows = statement
            .query_map(params![query, limit], read_stored)
            .map_err(store_err)?;
        let stored = rows
            .collect::<rusqlite::Result<Vec<StoredRow>>>()
            .map_err(store_err)?;
        decode_rows(stored)
    }
}

fn store_err(error: rusqlite::Error) -> CoreError {
    CoreError::Store(error.to_string())
}

#[derive(Debug)]
struct StoredRow {
    platform: String,
    room_id: String,
    id: String,
    timestamp: i64,
    is_from_me: bool,
    content_json: String,
    status: String,
}

fn read_stored(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredRow> {
    Ok(StoredRow {
        platform: row.get(0)?,
        room_id: row.get(1)?,
        id: row.get(2)?,
        timestamp: row.get(3)?,
        is_from_me: row.get::<_, i64>(4)? != 0,
        content_json: row.get(5)?,
        status: row.get(6)?,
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
        Ok(UnifiedMessage::restore(
            platform,
            RoomId::new(self.room_id),
            MessageId::new(self.id),
            self.timestamp,
            self.is_from_me,
            content,
            status,
        ))
    }
}
