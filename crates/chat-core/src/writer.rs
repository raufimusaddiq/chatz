//! The dedicated store writer thread (T-36).
//!
//! The UI thread no longer writes SQLite per message. Jobs travel over a
//! bounded queue to one worker thread that applies them in arrival order, one
//! transaction per batch (up to [`STORE_BATCH_MAX`] rows or the
//! [`STORE_BATCH_WINDOW`] window), with the FTS triggers inside the same
//! transaction. WAL + `synchronous=NORMAL` + `busy_timeout` let the reader
//! connection (the UI) page while the worker commits. Shutdown drops the
//! queue sender; the worker flushes everything still queued before it exits,
//! so no accepted job is lost.

use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, Statement, params};
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::time::timeout;

use crate::avatar::AvatarRef;
use crate::model::{MessageId, MessageStatus, Platform, RoomId, UnifiedMessage};
use crate::provider::CoreError;
use crate::store::{
    CONTACTS_AVATAR_UPSERT_SQL, CONTACTS_NAME_UPSERT_SQL, ROOMS_UPSERT_SQL, RoomRecord, STATUS_SQL,
    UPSERT_SQL, avatar_json, message_json, room_bind, store_err, toggle_reactions_json,
};

/// Largest number of jobs in one transaction. Equal to the queue capacity:
/// a full queue commits at once instead of waiting out the window.
///
/// ponytail: raised together with [`STORE_QUEUE_CAPACITY`] when the import
/// budget grows; the 50 ms window still amortizes the trickle case.
pub const STORE_BATCH_MAX: usize = 256;

/// Longest a partial batch waits for more work before committing.
pub const STORE_BATCH_WINDOW: Duration = Duration::from_millis(50);

/// Bounded job queue (BLUEPRINT 7D: no unbounded channels). The provider
/// readers block behind it; the UI never blocks on it.
pub const STORE_QUEUE_CAPACITY: usize = 256;

/// One unit of work for the writer thread.
#[derive(Debug, Clone)]
pub enum StoreJob {
    Message(UnifiedMessage),
    Room(RoomRecord),
    /// A status update, ordered behind the message jobs it belongs to: one
    /// queue, one connection, FIFO.
    Status {
        platform: Platform,
        room_id: RoomId,
        message_id: MessageId,
        status: MessageStatus,
    },
    /// T-47: contact/sender name update.
    Contact {
        platform: Platform,
        owner: RoomId,
        full_name: Option<String>,
        push_name: Option<String>,
    },
    /// T-47: contact/sender avatar update.
    Avatar {
        platform: Platform,
        owner: RoomId,
        avatar: Option<AvatarRef>,
    },
    /// Item 9: one emoji reaction set/cleared on a stored row. Applied as a
    /// read-modify-write through the same pure rule as the reducer, ordered
    /// behind the message jobs it belongs to: one queue, one connection, FIFO.
    Reaction {
        platform: Platform,
        room_id: RoomId,
        message_id: MessageId,
        emoji: String,
        present: bool,
    },
    /// Remove one platform's rows. Processed in order: jobs queued before it
    /// are applied, then deleted — nothing for that platform survives.
    Purge(Platform),
}

/// A spawned batched writer: one queue, one worker. Drop (or an explicit
/// take-and-drop) flushes the queue and joins the worker.
#[derive(Debug)]
pub struct StoreWriter {
    jobs: Option<Sender<StoreJob>>,
    errors: Receiver<String>,
    worker: Option<JoinHandle<()>>,
}

impl StoreWriter {
    /// Spawns the worker on `conn` — its own connection, opened with
    /// [`crate::store::open_writer`]; the UI keeps the reader connection.
    pub fn spawn(conn: Connection) -> Result<Self, CoreError> {
        let (jobs, job_rx) = mpsc::channel(STORE_QUEUE_CAPACITY);
        let (err_tx, err_rx) = mpsc::channel(STORE_QUEUE_CAPACITY);
        let worker = std::thread::Builder::new()
            .name("chatmux-store-writer".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        eprintln!("chatmux: store writer runtime failed: {error}");
                        return;
                    }
                };
                runtime.block_on(writer_loop(conn, job_rx, err_tx));
            })
            .map_err(|error| CoreError::Store(error.to_string()))?;
        Ok(Self {
            jobs: Some(jobs),
            errors: err_rx,
            worker: Some(worker),
        })
    }

    /// Queues one job. `false` means the queue is full or the worker is gone:
    /// the caller holds the job for the next frame (backpressure) or writes
    /// synchronously — it never blocks.
    pub fn push(&self, job: StoreJob) -> bool {
        self.jobs
            .as_ref()
            .is_some_and(|jobs| jobs.try_send(job).is_ok())
    }

    /// Whether the worker is still attached. A dead worker (spawn/runtime
    /// failure) means the caller writes synchronously instead of holding.
    pub fn alive(&self) -> bool {
        self.jobs
            .as_ref()
            .is_some_and(|jobs| !jobs.is_closed())
    }

    /// Queues every job, blocking for capacity: the shutdown path, where the
    /// worker keeps committing, so the wait is bounded by the drain. A dead
    /// worker drops the jobs (nothing left to write them).
    pub fn push_all(&self, jobs: Vec<StoreJob>) {
        for job in jobs {
            if let Some(sender) = self.jobs.as_ref() {
                let _ = sender.blocking_send(job);
            }
        }
    }

    /// Takes every writer failure reported so far, in order.
    pub fn drain_errors(&mut self) -> Vec<String> {
        let mut drained = Vec::new();
        while let Ok(text) = self.errors.try_recv() {
            drained.push(text);
        }
        drained
    }
}

impl Drop for StoreWriter {
    fn drop(&mut self) {
        // Shutdown: dropping the only sender ends the worker's queue after it
        // drains (`recv` -> None), so every accepted job is applied before the
        // join returns. The wait is bounded by the drain itself (queue <=
        // STORE_QUEUE_CAPACITY, one transaction per batch).
        self.jobs = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Prepared statements reused across every batch (T-36: no per-job prepare).
struct BatchStatements<'a> {
    message: Statement<'a>,
    room: Statement<'a>,
    status: Statement<'a>,
    contact_name: Statement<'a>,
    contact_avatar: Statement<'a>,
    /// Item 9: the reaction read-modify-write pair.
    reaction_read: Statement<'a>,
    reaction_write: Statement<'a>,
}

const REACTION_READ_SQL: &str =
    "SELECT reactions_json FROM messages WHERE platform = ?1 AND room_id = ?2 AND id = ?3";
const REACTION_WRITE_SQL: &str =
    "UPDATE messages SET reactions_json = ?4 WHERE platform = ?1 AND room_id = ?2 AND id = ?3";

impl<'a> BatchStatements<'a> {
    fn prepare(conn: &'a Connection) -> Result<Self, CoreError> {
        Ok(Self {
            message: conn.prepare(UPSERT_SQL).map_err(store_err)?,
            room: conn.prepare(ROOMS_UPSERT_SQL).map_err(store_err)?,
            status: conn.prepare(STATUS_SQL).map_err(store_err)?,
            contact_name: conn.prepare(CONTACTS_NAME_UPSERT_SQL).map_err(store_err)?,
            contact_avatar: conn.prepare(CONTACTS_AVATAR_UPSERT_SQL).map_err(store_err)?,
            reaction_read: conn.prepare(REACTION_READ_SQL).map_err(store_err)?,
            reaction_write: conn.prepare(REACTION_WRITE_SQL).map_err(store_err)?,
        })
    }
}

/// The worker: receive jobs, batch them, commit one transaction per batch.
///
/// The batch window commits a partial batch after [`STORE_BATCH_WINDOW`] of
/// waiting; a full batch ([`STORE_BATCH_MAX`]) commits immediately. When the
/// queue sender is gone (shutdown), every remaining job is applied before the
/// thread exits — nothing accepted is lost.
///
/// LAW: store_flush_on_shutdown
async fn writer_loop(conn: Connection, mut jobs: Receiver<StoreJob>, errors: Sender<String>) {
    let mut statements = match BatchStatements::prepare(&conn) {
        Ok(statements) => statements,
        Err(error) => {
            report(&errors, format!("store writer prepare failed: {error}"));
            return;
        }
    };
    let mut batch: Vec<StoreJob> = Vec::with_capacity(STORE_BATCH_MAX);
    let mut batch_started: Option<Instant> = None;

    loop {
        let next = match batch_started {
            None => match jobs.recv().await {
                Some(job) => Ok(Some(job)),
                None => Err(()),
            },
            Some(started_at) => {
                let left = STORE_BATCH_WINDOW.saturating_sub(started_at.elapsed());
                match timeout(left, jobs.recv()).await {
                    Ok(Some(job)) => Ok(Some(job)),
                    Ok(None) => Err(()),
                    Err(_elapsed) => Ok(None),
                }
            }
        };
        match next {
            Ok(Some(job)) => {
                if batch.is_empty() {
                    batch_started = Some(Instant::now());
                }
                batch.push(job);
                if batch.len() >= STORE_BATCH_MAX {
                    apply_store_batch(&conn, &batch, &mut statements, &errors);
                    batch.clear();
                    batch_started = None;
                }
            }
            // The window elapsed: commit the partial batch, keep waiting.
            Ok(None) => {
                if !batch.is_empty() {
                    apply_store_batch(&conn, &batch, &mut statements, &errors);
                    batch.clear();
                    batch_started = None;
                }
            }
            // Shutdown: the sender is gone and the queue is drained. Flush
            // whatever remains, then exit.
            Err(()) => {
                if !batch.is_empty() {
                    apply_store_batch(&conn, &batch, &mut statements, &errors);
                    batch.clear();
                }
                break;
            }
        }
    }
}

/// Applies one batch in arrival order: one transaction, the prepared
/// statements reused across batches, FTS triggers inside the same
/// transaction. A failed job is reported and skipped; the batch keeps going.
///
/// LAW: store_batch_preserves_order
fn apply_store_batch(
    conn: &Connection,
    batch: &[StoreJob],
    statements: &mut BatchStatements<'_>,
    errors: &Sender<String>,
) {
    let tx = match conn.unchecked_transaction() {
        Ok(tx) => tx,
        Err(error) => {
            report(errors, format!("store batch failed: {error}"));
            return;
        }
    };
    for job in batch {
        let result = match job {
            StoreJob::Message(message) => upsert_in_tx(&mut statements.message, message),
            StoreJob::Room(record) => room_in_tx(&mut statements.room, record),
            StoreJob::Status {
                platform,
                room_id,
                message_id,
                status,
            } => status_in_tx(&mut statements.status, *platform, room_id, message_id, *status),
            StoreJob::Contact {
                platform,
                owner,
                full_name,
                push_name,
            } => contact_in_tx(
                &mut statements.contact_name,
                *platform,
                owner,
                full_name.as_deref(),
                push_name.as_deref(),
            ),
            StoreJob::Avatar {
                platform,
                owner,
                avatar,
            } => avatar_in_tx(&mut statements.contact_avatar, *platform, owner, avatar.as_ref()),
            StoreJob::Reaction {
                platform,
                room_id,
                message_id,
                emoji,
                present,
            } => reaction_in_tx(
                &mut statements.reaction_read,
                &mut statements.reaction_write,
                *platform,
                room_id,
                message_id,
                emoji,
                *present,
            ),
            StoreJob::Purge(platform) => purge_in_tx(&tx, *platform),
        };
        if let Err(text) = result {
            report(errors, text);
        }
    }
    if let Err(error) = tx.commit() {
        report(errors, format!("store commit failed: {error}"));
    }
}

fn upsert_in_tx(
    statement: &mut Statement<'_>,
    message: &UnifiedMessage,
) -> Result<(), String> {
    let (content_json, media_json, reactions_json) =
        message_json(message).map_err(|error| error.to_string())?;
    let is_from_me = if message.is_from_me() { 1_i64 } else { 0_i64 };
    statement
        .execute(params![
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
        ])
        .map_err(|error| format!("store upsert failed: {error}"))?;
    Ok(())
}

/// Item 9: the writer's reaction read-modify-write, inside the batch's
/// transaction: read the stored set, apply the pure rule, write it back. A
/// missing row is skipped (the message was purged or never stored).
fn reaction_in_tx(
    read: &mut Statement<'_>,
    write: &mut Statement<'_>,
    platform: Platform,
    room_id: &RoomId,
    message_id: &MessageId,
    emoji: &str,
    present: bool,
) -> Result<(), String> {
    let current: Option<String> = read
        .query_row(
            params![
                platform.as_str(),
                room_id.as_str(),
                message_id.as_str(),
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("store reaction read failed: {error}"))?;
    let Some(current) = current else {
        return Ok(());
    };
    let updated =
        toggle_reactions_json(&current, emoji, present).map_err(|error| error.to_string())?;
    write
        .execute(params![
            platform.as_str(),
            room_id.as_str(),
            message_id.as_str(),
            updated,
        ])
        .map_err(|error| format!("store reaction write failed: {error}"))?;
    Ok(())
}

fn room_in_tx(statement: &mut Statement<'_>, record: &RoomRecord) -> Result<(), String> {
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
    ) = room_bind(record).map_err(|error| error.to_string())?;
    statement
        .execute(params![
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
        ])
        .map_err(|error| format!("store room write failed: {error}"))?;
    Ok(())
}

fn contact_in_tx(
    statement: &mut Statement<'_>,
    platform: Platform,
    owner: &RoomId,
    full_name: Option<&str>,
    push_name: Option<&str>,
) -> Result<(), String> {
    statement
        .execute(params![
            platform.as_str(),
            owner.as_str(),
            full_name.unwrap_or(""),
            push_name.unwrap_or(""),
        ])
        .map_err(|error| format!("store contact write failed: {error}"))?;
    Ok(())
}

fn avatar_in_tx(
    statement: &mut Statement<'_>,
    platform: Platform,
    owner: &RoomId,
    avatar: Option<&AvatarRef>,
) -> Result<(), String> {
    let json = avatar_json(avatar).map_err(|error| error.to_string())?;
    statement
        .execute(params![platform.as_str(), owner.as_str(), json])
        .map_err(|error| format!("store avatar write failed: {error}"))?;
    Ok(())
}

fn status_in_tx(
    statement: &mut Statement<'_>,
    platform: Platform,
    room_id: &RoomId,
    message_id: &MessageId,
    status: MessageStatus,
) -> Result<(), String> {
    statement
        .execute(params![
            platform.as_str(),
            room_id.as_str(),
            message_id.as_str(),
            status.as_str(),
        ])
        .map_err(|error| format!("store status update failed: {error}"))?;
    Ok(())
}

/// One platform's rows, messages and rooms alike, inside the batch's
/// transaction: jobs queued before this purge are applied first, then
/// deleted — nothing for the platform survives.
///
/// LAW: store_purge_after_queue
fn purge_in_tx(tx: &rusqlite::Transaction<'_>, platform: Platform) -> Result<(), String> {
    tx.execute(
        "DELETE FROM messages WHERE platform = ?1",
        params![platform.as_str()],
    )
    .map_err(|error| format!("store purge failed: {error}"))?;
    tx.execute(
        "DELETE FROM rooms WHERE platform = ?1",
        params![platform.as_str()],
    )
    .map_err(|error| format!("store purge failed: {error}"))?;
    tx.execute(
        "DELETE FROM contacts WHERE platform = ?1",
        params![platform.as_str()],
    )
    .map_err(|error| format!("store purge failed: {error}"))?;
    Ok(())
}

/// A writer failure stays visible: console always, the bounded error channel
/// when it has room (the UI drains it into `store_error`).
fn report(errors: &Sender<String>, text: String) {
    eprintln!("chatmux: {text}");
    let _ = errors.try_send(text);
}