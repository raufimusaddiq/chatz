#![forbid(unsafe_code)]

//! Native WhatsApp provider over `whatsapp-rust` (T-49).
//!
//! Same surface as the other native providers (provider-telegram is the
//! model): the UI thread owns [`crate::WhatsAppProvider`] handles and a
//! bounded mpsc(256) command channel; a worker thread runs the whatsapp-rust
//! client and reports owned `ProviderEvent`s upward. The event shapes are the
//! ones the Go sidecar emitted (room_upserted / message_received /
//! contact_upserted / typing / sync_progress / send_ack), so chat-core and
//! app-ui need no change beyond the provider swap.
//!
//! The session lives in the app data dir (`wa-native.sqlite`, never
//! committed, never logged). A stored session reconnects without pairing;
//! a fresh store -- or one a logout just deleted -- waits for a QR scan.
//!
//! ## Backend strategy and the pinned `whatsapp-rust` (T-12)
//!
//! Native `whatsapp-rust` is the default WhatsApp backend (since T-50). The
//! legacy Go sidecar (`whatsmeow`) is the fallback: Settings > General >
//! "WhatsApp backend" switches between them and persists the choice in
//! `settings.json`, and `CHATMUX_WHATSAPP_BACKEND=sidecar|native` overrides
//! that stored choice for one run. Each backend keeps its own session store,
//! so switching backends may require a fresh QR link, and the switch applies
//! after a restart.
//!
//! Upgrade stability: `whatsapp-rust` is a pre-release library, so the pin is
//! exact (`=0.8.0`, see Cargo.toml) and the lockfile is the contract. Bump the
//! pin only after `whatsapp_smoke` passes against it; until a new version has
//! proven parity, the sidecar fallback stays one Settings switch away.

pub mod appstate;
pub mod history;
pub mod logs;
pub mod media;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chat_core::{
    AuthState, AvatarRef, ChatProvider, ConnectedToken, CoreError, MessageContent, MessageId,
    MessageStatus, Platform, ProviderEvent, Room, RoomId, SyncPhase, UnifiedMessage,
    preferred_name, relink_clears_local, relink_next_auth, relink_notifies_removal,
    url_path_version,
};
use provider_sidecar::{SyncWatch, spawn_sync_watchdog};
use tokio::sync::mpsc;
use whatsapp_rust::DeregistrationOutcome;
use whatsapp_rust::prelude::*;
use whatsapp_rust::protobuf::MessageField;
use whatsapp_rust::wacore::stanza::groups::GroupNotificationAction;
use whatsapp_rust::wacore::types::presence::{ChatActivity, ReceiptType};
use whatsapp_rust::wacore_binary::JidExt;
use whatsapp_rust::{
    ProfilePictureLookup, ProfilePictureRequest, ProfilePictureTarget, ProfilePictureType,
};

use self::appstate::{
    AppStateTracker, archive_update_events, contact_update_events, group_room_event,
    mute_update_events, parse_patch_name, peer_kind_for_jid, pin_update_events,
    resync_missing_collections, seed_group_rooms,
};
use self::history::{FetchPlan, HistoryFetchTracker, settle_event};
use self::logs::NativeLogger;
use self::media::{WhatsAppFetcherHandle, extract_media_ref, send_file_with_client};

/// Bounded timeout waiting for server device deregistration on Logout/Relink.
const LOGOUT_TIMEOUT: Duration = Duration::from_secs(15);

/// Bounded provider -> UI channel and UI -> provider command channel.
pub const CHANNEL_CAPACITY: usize = 256;

/// Local send sequence: every outgoing command gets a non-empty request id
/// so a failure can be reported before the server assigns a message id.
static SEND_SEQ: AtomicU64 = AtomicU64::new(0);

fn next_req_id() -> MessageId {
    MessageId::new(format!(
        "wa-req-{}",
        SEND_SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| i64::try_from(since.as_millis()).unwrap_or(i64::MAX))
}

/// Wakes the rune event loop after an event is queued.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// Marker for the native WhatsApp platform capability token.
#[derive(Debug, Clone, Copy)]
pub struct WhatsAppMark;

/// Everything the UI can ask the native WhatsApp worker to do.
#[derive(Debug)]
pub enum WhatsAppCommand {
    SendText {
        room: RoomId,
        text: String,
        /// The message being replied to, when any (T-29 pipeline).
        reply_to: Option<MessageId>,
        /// Local request id used to report a failure before the server
        /// assigns a message id. Never empty.
        req_id: MessageId,
    },
    SendFile {
        room: RoomId,
        path: PathBuf,
        req_id: MessageId,
    },
    /// Mark one opened room read on the server (T-49 receipts).
    MarkRead {
        room: RoomId,
    },
    FetchHistory {
        room: RoomId,
        before: Option<MessageId>,
        limit: u32,
    },
    Typing {
        room: RoomId,
        typing: bool,
    },
    FetchAvatar {
        owner: RoomId,
    },
    /// Log the linked device out cleanly, clear the session, and rebuild a fresh
    /// QR flow (`relink_next_auth`).
    Relink,
    /// Log the linked device out cleanly, clear the session, and stop the worker
    /// without starting a fresh QR flow (explicit UI Sign out).
    SignOut,
}

/// Failures inside the provider (distinct from chat-core's `CoreError`).
#[derive(Debug, thiserror::Error)]
pub enum WhatsAppError {
    #[error("whatsapp data dir io: {0}")]
    Io(String),
    #[error("whatsapp session store: {0}")]
    Store(String),
    #[error("whatsapp client: {0}")]
    Client(String),
    #[error("whatsapp command queue is full")]
    QueueFull,
}

/// Session database and log location: the app data dir, never the repository.
#[derive(Debug, Clone)]
pub struct WhatsAppConfig {
    pub data_dir: PathBuf,
    pub logs_dir: Option<PathBuf>,
}

impl WhatsAppConfig {
    /// OS data dir: %APPDATA% on Windows, XDG elsewhere; `.chatmux` fallback.
    pub fn load() -> Result<Self, WhatsAppError> {
        let dir = app_data_dir();
        Ok(Self {
            logs_dir: Some(dir.join("logs")),
            data_dir: dir,
        })
    }

    pub fn with_logs_dir(mut self, logs_dir: PathBuf) -> Self {
        self.logs_dir = Some(logs_dir);
        self
    }

    /// The native session database. A logout deletes it, so its presence is
    /// the session-reuse signal.
    pub fn session_path(&self) -> PathBuf {
        self.data_dir.join("wa-native.sqlite")
    }
}

/// OS config dir: %APPDATA% on Windows, XDG_CONFIG_HOME or ~/.config
/// elsewhere (same choice as provider-telegram).
fn app_data_dir() -> PathBuf {
    if cfg!(windows) {
        for key in ["APPDATA", "LOCALAPPDATA"] {
            if let Some(dir) = std::env::var_os(key) {
                return PathBuf::from(dir).join("ChatMux");
            }
        }
    } else {
        if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
            return PathBuf::from(dir).join("ChatMux");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(".config").join("ChatMux");
        }
    }
    PathBuf::from(".chatmux")
}

// ---------------------------------------------------------------------------
// Pure state rules (the laws' Rust mirrors)
// ---------------------------------------------------------------------------

/// Session reuse vs re-link: a stored session restores Connected without a
/// new pairing; a fresh store -- including one a logout just deleted --
/// waits for a QR scan. Mirrors `wa_native_auth_start` in `spec/LAWS.bend`.
///
/// LAW: wa_native_session_reuses
/// LAW: wa_native_fresh_pairs
pub fn wa_native_auth_start(session_exists: bool) -> AuthState {
    if session_exists {
        AuthState::Connected
    } else {
        AuthState::WaitingForQr
    }
}

/// The recent-history window is complete only when the phone delivered both
/// the initial bootstrap and the recent chunk, or reported 100% progress;
/// WhatsApp often never reports 100%, so the two chunk types are the
/// deterministic signal. Mirrors `wa_history_window_complete` in
/// `spec/LAWS.bend`.
///
/// LAW: wa_native_history_both_types
/// LAW: wa_native_history_full_progress
/// LAW: wa_native_history_partial_not_complete
pub fn wa_history_window_complete(bootstrap: bool, recent: bool, progress_done: u32) -> bool {
    (bootstrap && recent) || progress_done >= 100
}

/// Which history-sync chunk types this session has already seen.
#[derive(Debug, Default)]
pub struct HistoryWindow {
    pub bootstrap: bool,
    pub recent: bool,
}

impl HistoryWindow {
    /// Records one chunk type. Only INITIAL_BOOTSTRAP and RECENT complete the
    /// recent window (the sidecar's `markHistoryType` rule).
    pub fn observe(&mut self, sync_type: Option<wa::history_sync::HistorySyncType>) {
        match sync_type {
            Some(wa::history_sync::HistorySyncType::INITIAL_BOOTSTRAP) => self.bootstrap = true,
            Some(wa::history_sync::HistorySyncType::RECENT) => self.recent = true,
            _ => {}
        }
    }

    /// Completion including the progress shortcut.
    pub fn complete_with(&self, progress_done: u32) -> bool {
        wa_history_window_complete(self.bootstrap, self.recent, progress_done)
    }
}

/// One contact's learned names. Full and push stay separate so a later push
/// name never overwrites a full name; the UI resolves full > push > JID.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PersonName {
    full: Option<String>,
    push: Option<String>,
}

/// Learned names keyed by JID string, shared between the event handler and
/// the command loop.
#[derive(Debug, Default)]
pub struct NameBook {
    entries: BTreeMap<String, PersonName>,
}

impl NameBook {
    /// Records a push-style name (group subject, history push name). Empty
    /// values are ignored; a newer push name replaces the previous one and
    /// never touches the full name.
    pub fn remember_push(&mut self, jid: &str, name: &str) {
        let (jid, name) = (jid.trim(), name.trim());
        if jid.is_empty() || name.is_empty() {
            return;
        }
        self.entries
            .entry(jid.to_owned())
            .or_default()
            .push = Some(name.to_owned());
    }

    /// Records a contact full name from app state or history. It never
    /// erases an existing full name with an empty value.
    pub fn remember_full(&mut self, jid: &str, name: &str) {
        let (jid, name) = (jid.trim(), name.trim());
        if jid.is_empty() || name.is_empty() {
            return;
        }
        self.entries
            .entry(jid.to_owned())
            .or_default()
            .full = Some(name.to_owned());
    }

    /// full > push, the existing `preferred_name` law; `None` when neither
    /// is known (the caller falls back to a formatted JID, never a raw one).
    pub fn name_for(&self, jid: &str) -> Option<String> {
        let entry = self.entries.get(jid)?;
        let full = entry.full.as_deref();
        let push = entry.push.as_deref();
        let resolved = preferred_name(full, push, "");
        if resolved.is_empty() { None } else { Some(resolved) }
    }
}

/// Last-resort room/sender label: a formatted phone or a kind word -- never
/// a raw JID (the sidecar's `formatJIDName`).
pub fn jid_label(jid: &str) -> String {
    let Some((user, server)) = jid.split_once('@') else {
        return if jid.trim().is_empty() {
            String::from("Unknown")
        } else {
            format!("+{}", jid.trim())
        };
    };
    match server {
        "g.us" => String::from("Group"),
        "newsletter" => String::from("Channel"),
        "broadcast" => String::from("Broadcast"),
        _ => {
            let user = user.trim();
            if user.is_empty() {
                String::from("Chat")
            } else if user.starts_with('+') {
                user.to_owned()
            } else {
                format!("+{user}")
            }
        }
    }
}

/// The only title the UI sees for a room: a learned name first, then a
/// formatted JID (never a raw one).
pub fn room_title(names: &NameBook, jid: &str) -> String {
    names.name_for(jid).unwrap_or_else(|| jid_label(jid))
}

/// Labels one message's sender. Our own sends are "You"; group participants
/// and DM contacts resolve to a human name, then the stanza push name, then
/// a formatted JID.
pub fn sender_label(names: &NameBook, sender: &str, push_name: &str, from_me: bool) -> String {
    if from_me {
        return String::from("You");
    }
    if let Some(name) = names.name_for(sender) {
        return name;
    }
    let push = push_name.trim();
    if !push.is_empty() {
        return push.to_owned();
    }
    jid_label(sender)
}

/// The sidecar's `truncateText`: 64 KiB cap with an ellipsis.
pub fn truncate_text(text: &str) -> String {
    const MAX_TEXT_BYTES: usize = 64 * 1024;
    if text.len() <= MAX_TEXT_BYTES {
        return text.to_owned();
    }
    let mut out = String::new();
    for ch in text.chars() {
        if out.len() + ch.len_utf8() > MAX_TEXT_BYTES - 3 {
            break;
        }
        out.push(ch);
    }
    out.push_str("...");
    out
}

/// The body of one `wa::Message` as [`MessageContent`], mirroring the
/// sidecar's `contentOf`: text, an image url, a document name; everything
/// else is `Unsupported`. Media metadata follows in T-50.
pub fn content_of(message: &wa::Message) -> MessageContent {
    if let Some(text) = message.text_content() {
        let text = text.trim();
        if !text.is_empty() {
            return MessageContent::Text(truncate_text(text));
        }
    }
    if let Some(image) = message.image_message.as_option()
        && let Some(url) = image.url.as_deref()
        && !url.is_empty()
    {
        return MessageContent::Image {
            url: truncate_text(url),
        };
    }
    if let Some(document) = message.document_message.as_option()
        && let Some(name) = document.file_name.as_deref()
        && !name.is_empty()
    {
        return MessageContent::File {
            name: truncate_text(name),
            size: document.file_length.unwrap_or(0),
            path: None,
        };
    }
    MessageContent::Unsupported
}

/// The two events one live (or history) message produces: the room row and
/// the message itself. Pure, so the offline smoke drives it. Status mirrors
/// the sidecar: an own echo is Delivered, an incoming message Read.
#[allow(clippy::too_many_arguments)]
pub fn live_message_events(
    jid: &str,
    message_id: &str,
    timestamp_ms: i64,
    from_me: bool,
    sender: &str,
    push_name: &str,
    content: MessageContent,
    names: &NameBook,
) -> Vec<ProviderEvent> {
    let room_id = RoomId::new(jid.to_owned());
    let status = if from_me {
        MessageStatus::Delivered
    } else {
        MessageStatus::Read
    };
    let mut message = UnifiedMessage::new(
        Platform::WhatsApp,
        room_id.clone(),
        MessageId::new(message_id.to_owned()),
        timestamp_ms,
        from_me,
        content,
    );
    message.advance_status(status);
    message.set_sender_name(Some(sender_label(names, sender, push_name, from_me)));
    if !from_me {
        let bare = normalize_jid(sender);
        if !bare.is_empty() {
            message.set_sender_id(Some(RoomId::new(bare)));
        }
    }
    vec![
        ProviderEvent::RoomUpserted {
            room: Room {
                id: room_id,
                platform: Platform::WhatsApp,
                name: room_title(names, jid),
            },
        },
        ProviderEvent::MessageReceived { message },
    ]
}

fn normalize_jid(jid: &str) -> String {
    let trimmed = jid.trim();
    if let Some((user, server)) = trimmed.split_once('@') {
        let bare_user = user.split(':').next().unwrap_or(user);
        format!("{bare_user}@{server}")
    } else {
        trimmed.to_owned()
    }
}

/// Maps one `whatsapp-rust` picture lookup outcome to a `ProviderEvent`.
/// `NotFound` and `NotAuthorized` clear any cached avatar (`avatar: None`) so
/// privacy-hidden users fall back to initials; `Unchanged` emits nothing.
pub fn avatar_event_from_lookup(
    owner: &RoomId,
    lookup: &ProfilePictureLookup,
) -> Option<ProviderEvent> {
    let avatar = match lookup {
        ProfilePictureLookup::Found(pic) => {
            if !pic.url.starts_with("https://") {
                return None;
            }
            let version = if pic.id.is_empty() {
                url_path_version(&pic.url)
            } else {
                pic.id.clone()
            };
            Some(AvatarRef {
                platform: Platform::WhatsApp,
                owner: owner.clone(),
                version,
                url: Some(pic.url.clone()),
            })
        }
        ProfilePictureLookup::NotFound | ProfilePictureLookup::NotAuthorized => None,
        ProfilePictureLookup::Unchanged | _ => return None,
    };
    Some(ProviderEvent::AvatarUpserted {
        platform: Platform::WhatsApp,
        owner: owner.clone(),
        avatar,
    })
}

/// Turns one decoded HistorySync blob into the same room_upserted /
/// message_received / contact_upserted / media_upserted events as live
/// traffic, plus the learned names. Pure: the smoke feeds it a recorded fixture.
pub fn history_sync_events(
    sync: &wa::HistorySync,
    names: &mut NameBook,
    window: &mut HistoryWindow,
) -> Vec<ProviderEvent> {
    history_sync_batch(sync, names, window).events
}

struct HistoryBatch {
    events: Vec<ProviderEvent>,
    row_counts: BTreeMap<RoomId, usize>,
    cursors: Vec<(RoomId, String, bool, i64)>,
    rooms: Vec<String>,
}

fn conversation_dialog_event(conversation: &wa::Conversation) -> Option<ProviderEvent> {
    let unread = conversation.unread_count;
    let pinned = conversation.pinned.is_some_and(|p| p > 0);
    let archived = conversation.archived == Some(true);
    let mute_until = conversation
        .mute_end_time
        .filter(|m| *m > 0)
        .and_then(|secs| i64::try_from(secs).ok())
        .map(|secs| secs.saturating_mul(1000));
    if unread.is_none() && !pinned && !archived && mute_until.is_none() {
        return None;
    }
    let last_timestamp = conversation
        .last_msg_timestamp
        .or(conversation.conversation_timestamp)
        .and_then(|secs| i64::try_from(secs).ok())
        .map(|secs| secs.saturating_mul(1000));
    Some(ProviderEvent::DialogUpserted {
        platform: Platform::WhatsApp,
        room_id: RoomId::new(conversation.id.clone()),
        unread: unread.unwrap_or(0),
        pinned,
        archived,
        mute_until,
        peer_kind: peer_kind_for_jid(&conversation.id),
        last_preview: None,
        last_timestamp,
    })
}

fn history_sync_batch(
    sync: &wa::HistorySync,
    names: &mut NameBook,
    window: &mut HistoryWindow,
) -> HistoryBatch {
    let mut events = Vec::new();
    let mut row_counts: BTreeMap<RoomId, usize> = BTreeMap::new();
    let mut cursors = Vec::new();
    let mut rooms = Vec::new();

    // Learn names first so both room titles and sender labels are human.
    for push in &sync.pushnames {
        if let (Some(id), Some(name)) = (push.id.as_deref(), push.pushname.as_deref()) {
            names.remember_push(id, name);
        }
    }
    for contact in &sync.inline_contacts {
        let full = contact
            .full_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let push = [contact.first_name.as_deref(), contact.username.as_deref()]
            .into_iter()
            .flatten()
            .map(str::trim)
            .find(|value| !value.is_empty())
            .map(str::to_owned);
        if full.is_none() && push.is_none() {
            continue;
        }
        let pn = contact.pn_jid.as_deref().unwrap_or("");
        let lid = contact.lid_jid.as_deref().unwrap_or("");
        if let Some(full) = full {
            names.remember_full(pn, full);
            names.remember_full(lid, full);
        }
        if let Some(push) = push.as_deref() {
            names.remember_push(pn, push);
            names.remember_push(lid, push);
        }
        if !pn.is_empty() {
            events.push(ProviderEvent::ContactUpserted {
                platform: Platform::WhatsApp,
                room_id: RoomId::new(pn.to_owned()),
                full_name: full.map(str::to_owned),
                push_name: push,
            });
        }
    }
    for conversation in &sync.conversations {
        let jid = conversation.id.as_str();
        rooms.push(jid.to_owned());
        let name = [
            conversation.name.as_deref(),
            conversation.display_name.as_deref(),
            conversation.username.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|value| !value.is_empty());
        if let Some(name) = name {
            names.remember_push(jid, name);
            if let Some(pn) = conversation.pn_jid.as_deref() {
                names.remember_push(pn, name);
            }
            if let Some(lid) = conversation.lid_jid.as_deref() {
                names.remember_push(lid, name);
            }
        }
        events.push(ProviderEvent::RoomUpserted {
            room: Room {
                id: RoomId::new(jid.to_owned()),
                platform: Platform::WhatsApp,
                name: room_title(names, jid),
            },
        });
        if let Some(dialog) = conversation_dialog_event(conversation) {
            events.push(dialog);
        }
        let room_id = RoomId::new(jid.to_owned());
        let count_entry = row_counts.entry(room_id.clone()).or_insert(0);
        for item in &conversation.messages {
            let Some(web) = item.message.as_option() else {
                continue;
            };
            let Some(key) = web.key.as_option() else {
                continue;
            };
            let Some(id) = key.id.as_deref().filter(|value| !value.is_empty()) else {
                continue;
            };
            let Some(message) = web.message.as_option() else {
                continue;
            };
            let from_me = key.from_me.unwrap_or(false);
            let timestamp_ms = web
                .message_timestamp
                .and_then(|seconds| i64::try_from(seconds).ok())
                .map_or(0, |seconds| seconds.saturating_mul(1000));
            let sender = key
                .participant
                .as_deref()
                .filter(|value| !value.is_empty())
                .unwrap_or(jid);
            let push = web.push_name.as_deref().unwrap_or("");
            if !push.is_empty() && !from_me {
                names.remember_push(sender, push);
            }
            events.extend(live_message_events(
                jid,
                id,
                timestamp_ms,
                from_me,
                sender,
                push,
                content_of(message),
                names,
            ));
            if let Some(media) = extract_media_ref(message, jid, id) {
                events.push(ProviderEvent::MediaUpserted { media });
            }
            *count_entry = count_entry.saturating_add(1);
            cursors.push((room_id.clone(), id.to_owned(), from_me, timestamp_ms));
        }
    }
    window.observe(Some(sync.sync_type));
    HistoryBatch {
        events,
        row_counts,
        cursors,
        rooms,
    }
}

/// The status one receipt moves a message to. Mirrors the sidecar's
/// `handleReceipt`: read receipts are Read, delivery receipts Delivered;
/// anything else changes nothing.
pub fn receipt_status(receipt_type: &ReceiptType) -> Option<MessageStatus> {
    match receipt_type {
        ReceiptType::Delivered => Some(MessageStatus::Delivered),
        ReceiptType::Read | ReceiptType::ReadSelf => Some(MessageStatus::Read),
        _ => None,
    }
}

/// T-29 pipeline: the ack of one send, carrying the real server id so the
/// optimistic local row is replaced and the echo (same server id) matches.
pub fn send_ack_event(room: &RoomId, req_id: &MessageId, server_id: &str, text: &str) -> ProviderEvent {
    let mut message = UnifiedMessage::new(
        Platform::WhatsApp,
        room.clone(),
        MessageId::new(server_id.to_owned()),
        now_ms(),
        true,
        MessageContent::Text(text.to_owned()),
    );
    message.advance_status(MessageStatus::Sent);
    ProviderEvent::SendAck {
        platform: Platform::WhatsApp,
        room_id: room.clone(),
        req_id: req_id.clone(),
        otid: None,
        message,
    }
}

/// The visible failure of one send, against its request id.
pub fn send_failed_event(room: &RoomId, req_id: &MessageId) -> ProviderEvent {
    ProviderEvent::MessageStatusUpdated {
        platform: Platform::WhatsApp,
        room_id: room.clone(),
        message_id: req_id.clone(),
        status: MessageStatus::Failed,
    }
}

/// The outbound message for one send: a plain conversation, or the
/// extended-text variant when quoting (the sidecar's `sendText` rule).
pub fn build_send_message(text: &str, reply_to: Option<&MessageId>) -> wa::Message {
    let mut message = wa::Message::default();
    match reply_to {
        Some(reply) => {
            let mut extended = wa::message::ExtendedTextMessage::default();
            extended.text = Some(text.to_owned());
            let mut context = wa::ContextInfo::default();
            context.stanza_id = Some(reply.as_str().to_owned());
            extended.context_info = MessageField::some(context);
            message.extended_text_message = MessageField::some(extended);
        }
        None => message.conversation = Some(text.to_owned()),
    }
    message
}

// ---------------------------------------------------------------------------
// The UI-side handle
// ---------------------------------------------------------------------------

/// UI-side handle. Cheap to clone; all calls enqueue on the bounded channel.
#[derive(Debug, Clone)]
pub struct WhatsAppProvider {
    commands: mpsc::Sender<WhatsAppCommand>,
}

impl WhatsAppProvider {
    pub fn new(commands: mpsc::Sender<WhatsAppCommand>) -> Self {
        Self { commands }
    }

    pub fn mark_read(&self, room: RoomId) -> Result<(), WhatsAppError> {
        self.commands
            .try_send(WhatsAppCommand::MarkRead { room })
            .map_err(|_| WhatsAppError::QueueFull)
    }

    pub fn fetch_history(
        &self,
        room: RoomId,
        before: Option<MessageId>,
        limit: u32,
    ) -> Result<(), WhatsAppError> {
        self.commands
            .try_send(WhatsAppCommand::FetchHistory {
                room,
                before,
                limit,
            })
            .map_err(|_| WhatsAppError::QueueFull)
    }

    pub fn typing(&self, room: RoomId, typing: bool) -> Result<(), WhatsAppError> {
        self.commands
            .try_send(WhatsAppCommand::Typing { room, typing })
            .map_err(|_| WhatsAppError::QueueFull)
    }

    pub fn fetch_avatar(&self, owner: RoomId) -> Result<(), WhatsAppError> {
        self.commands
            .try_send(WhatsAppCommand::FetchAvatar { owner })
            .map_err(|_| WhatsAppError::QueueFull)
    }

    pub fn relink(&self) -> Result<(), WhatsAppError> {
        self.commands
            .try_send(WhatsAppCommand::Relink)
            .map_err(|_| WhatsAppError::QueueFull)
    }

    pub fn sign_out(&self) -> Result<(), WhatsAppError> {
        self.commands
            .try_send(WhatsAppCommand::SignOut)
            .map_err(|_| WhatsAppError::QueueFull)
    }

    pub fn logout(&self) -> Result<(), WhatsAppError> {
        self.relink()
    }
}

/// L4: sending is impossible without a `ConnectedToken` issued by chat-core.
impl ChatProvider for WhatsAppProvider {
    type Platform = WhatsAppMark;

    const SUPPORTS_FILES: bool = true;

    fn send_text(
        &self,
        token: &ConnectedToken<'_, Self::Platform>,
        room: &RoomId,
        text: &str,
        reply_to: Option<&MessageId>,
    ) -> Result<MessageId, CoreError> {
        if token.platform() != Platform::WhatsApp {
            return Err(CoreError::NotConnected(token.platform()));
        }
        let req_id = next_req_id();
        self.commands
            .try_send(WhatsAppCommand::SendText {
                room: room.clone(),
                text: text.to_owned(),
                reply_to: reply_to.cloned(),
                req_id: req_id.clone(),
            })
            .map_err(|_| CoreError::Provider(String::from("whatsapp command queue is full")))?;
        Ok(req_id)
    }

    fn send_file(
        &self,
        token: &ConnectedToken<'_, Self::Platform>,
        room: &RoomId,
        path: &Path,
    ) -> Result<MessageId, CoreError> {
        if token.platform() != Platform::WhatsApp {
            return Err(CoreError::NotConnected(token.platform()));
        }
        let req_id = next_req_id();
        self.commands
            .try_send(WhatsAppCommand::SendFile {
                room: room.clone(),
                path: path.to_path_buf(),
                req_id: req_id.clone(),
            })
            .map_err(|_| CoreError::Provider(String::from("whatsapp command queue is full")))?;
        Ok(req_id)
    }

    fn send_typing(
        &self,
        token: &ConnectedToken<'_, Self::Platform>,
        room: &RoomId,
        typing: bool,
    ) -> Result<(), CoreError> {
        if token.platform() != Platform::WhatsApp {
            return Err(CoreError::NotConnected(token.platform()));
        }
        self.commands
            .try_send(WhatsAppCommand::Typing {
                room: room.clone(),
                typing,
            })
            .map_err(|_| CoreError::Provider(String::from("whatsapp command queue is full")))
    }
}

// ---------------------------------------------------------------------------
// The worker
// ---------------------------------------------------------------------------

/// Shared worker state behind the event handler and command loop.
#[derive(Debug, Default)]
struct WorkerState {
    names: NameBook,
    window: HistoryWindow,
    appstate: AppStateTracker,
    history: HistoryFetchTracker,
    restored: bool,
    fresh_pairing: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn emit(
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    logger: &NativeLogger,
    event: ProviderEvent,
) -> bool {
    logger.event(&event);
    if events.send(event).await.is_err() {
        return false;
    }
    wake();
    true
}

async fn emit_sync(
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    logger: &NativeLogger,
    sync_watch: &SyncWatch,
    phase: SyncPhase,
    done: u32,
    total: Option<u32>,
) {
    sync_watch.observe(phase, done, total);
    let _ = emit(
        events,
        wake,
        logger,
        ProviderEvent::SyncProgress {
            platform: Platform::WhatsApp,
            phase,
            done,
            total,
        },
    )
    .await;
}

async fn emit_auth(
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    logger: &NativeLogger,
    state: AuthState,
    detail: Option<&str>,
) {
    let _ = emit(
        events,
        wake,
        logger,
        ProviderEvent::AuthChanged {
            platform: Platform::WhatsApp,
            state,
            detail: detail.map(str::to_owned),
            flow_id: None,
        },
    )
    .await;
}

/// The start-of-session announcement: a stored session is Connected with the
/// history already up to date; a fresh store waits for a QR scan and reports
/// the sync as connecting (the `wa_native_auth_start` law).
async fn emit_start(
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    logger: &NativeLogger,
    sync_watch: &SyncWatch,
    restored: bool,
) {
    emit_auth(events, wake, logger, wa_native_auth_start(restored), None).await;
    if restored {
        emit_sync(events, wake, logger, sync_watch, SyncPhase::UpToDate, 100, Some(100)).await;
    } else {
        emit_sync(events, wake, logger, sync_watch, SyncPhase::Connecting, 0, None).await;
    }
}

/// Builds the manual-removal notice when WhatsApp device deregistration did
/// not confirm cleanly (`relink_notifies_removal`).
pub fn relink_deregistered_notice(deregistration_confirmed: bool) -> Option<ProviderEvent> {
    if relink_notifies_removal(deregistration_confirmed) {
        Some(ProviderEvent::Notice {
            platform: Platform::WhatsApp,
            text: String::from(
                "Couldn't sign out this device from WhatsApp. On your phone open Linked devices and remove ChatMux.",
            ),
        })
    } else {
        None
    }
}

/// Completes local cleanup + notice decision for logout / re-link so the live
/// worker and offline smoke test share the exact `relink_*` transitions.
pub fn apply_relink_cleanup(
    session_path: &Path,
    deregistration_confirmed: bool,
    reconnect_qr: bool,
) -> (Option<ProviderEvent>, AuthState) {
    let notice = relink_deregistered_notice(deregistration_confirmed);
    let session_exists = session_path.exists()
        || session_path.with_extension("sqlite-wal").exists()
        || session_path.with_extension("sqlite-shm").exists();
    if relink_clears_local(session_exists, true) {
        remove_session_files(session_path);
    }
    let next = if reconnect_qr {
        relink_next_auth(session_exists, deregistration_confirmed)
    } else {
        AuthState::Disconnected
    };
    (notice, next)
}

/// The event handler's shared inputs. One clone per Bot build.
#[derive(Clone)]
struct HandlerShared {
    events: mpsc::Sender<ProviderEvent>,
    wake: Wake,
    state: Arc<Mutex<WorkerState>>,
    terminal: mpsc::Sender<TerminalReason>,
    logger: NativeLogger,
    sync_watch: Arc<SyncWatch>,
}

impl std::fmt::Debug for HandlerShared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HandlerShared")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalReason {
    LoggedOut,
    QrExhausted,
    Relink,
    SignOut,
}

fn spawn_after_connect(
    client: &Arc<Client>,
    shared: &HandlerShared,
    only: Option<Vec<whatsapp_rust::WAPatchName>>,
    force: bool,
) {
    let allowed = force || lock(&shared.state).appstate.claim_sync_slot();
    if !allowed {
        return;
    }
    let client = Arc::clone(client);
    let shared = shared.clone();
    tokio::spawn(async move {
        resync_missing_collections(&client, only, &shared.logger).await;
        let groups = seed_group_rooms(&client, &shared.logger).await;
        let mut to_emit = Vec::new();
        {
            let mut guard = lock(&shared.state);
            let worker = &mut *guard;
            for (jid, subject) in groups {
                if let Some(event) =
                    group_room_event(&jid, &subject, &mut worker.names, &mut worker.appstate)
                {
                    to_emit.push(event);
                }
            }
        }
        for event in to_emit {
            let _ = emit(&shared.events, &shared.wake, &shared.logger, event).await;
        }
    });
}

/// Maps one library event to `ProviderEvent`s and sends them. Runs on the
/// Bot's ordered delivery worker, never on the read loop.
async fn handle_event(event: Arc<Event>, client: &Arc<Client>, shared: &HandlerShared) {
    let HandlerShared {
        events,
        wake,
        state,
        terminal,
        logger,
        sync_watch,
    } = shared;
    match &*event {
        Event::PairingQrCode(qr) => {
            // The QR payload rides the AuthChanged detail in memory only;
            // the log path redacts it (log_event drops WaitingForQr detail).
            emit_auth(events, wake, logger, AuthState::WaitingForQr, Some(&qr.code)).await;
        }
        Event::PairSuccess(_) => {
            lock(state).fresh_pairing = true;
            sync_watch.connected(now_ms(), true);
            emit_auth(events, wake, logger, AuthState::Connected, Some("pair_success")).await;
            emit_sync(events, wake, logger, sync_watch, SyncPhase::Connecting, 0, None).await;
            spawn_after_connect(client, shared, None, true);
        }
        Event::Connected(_) => {
            let (restored, fresh_pairing) = {
                let guard = lock(state);
                (guard.restored, guard.fresh_pairing)
            };
            if restored && !fresh_pairing {
                sync_watch.connected(now_ms(), false);
                emit_auth(
                    events,
                    wake,
                    logger,
                    AuthState::Connected,
                    Some("restored_session"),
                )
                .await;
                emit_sync(
                    events,
                    wake,
                    logger,
                    sync_watch,
                    SyncPhase::UpToDate,
                    100,
                    Some(100),
                )
                .await;
            } else {
                sync_watch.connected(now_ms(), true);
                emit_sync(events, wake, logger, sync_watch, SyncPhase::Connecting, 0, None).await;
            }
            spawn_after_connect(client, shared, None, false);
        }
        Event::Disconnected(_) => {
            sync_watch.disconnected();
            emit_auth(
                events,
                wake,
                logger,
                AuthState::Disconnected,
                Some("socket disconnected"),
            )
            .await;
        }
        Event::LoggedOut(_) => {
            sync_watch.disconnected();
            let _ = terminal.send(TerminalReason::LoggedOut).await;
        }
        Event::PairingQrCodesExhausted(_) => {
            sync_watch.disconnected();
            let _ = terminal.send(TerminalReason::QrExhausted).await;
        }
        Event::ClientOutdated(_) => {
            emit_auth(
                events,
                wake,
                logger,
                AuthState::Error,
                Some("whatsapp client outdated"),
            )
            .await;
        }
        Event::StreamReplaced(_) => {
            emit_auth(
                events,
                wake,
                logger,
                AuthState::Error,
                Some("another device connected"),
            )
            .await;
        }
        Event::SelfPushNameUpdated(updated) => {
            let clean = updated.new_name.trim();
            if !clean.is_empty() {
                logger.line("self push name updated");
            }
        }
        Event::AppStateSyncFailed(failed) => {
            let retryable: Vec<_> = failed
                .retryable
                .iter()
                .filter_map(|raw| parse_patch_name(raw))
                .collect();
            if !retryable.is_empty() {
                logger.line("app state sync reported retryable collections; retrying");
                spawn_after_connect(client, shared, Some(retryable), true);
            }
        }
        Event::ContactUpdate(update) => {
            let jid = update.jid.to_non_ad().to_string();
            let mapped = {
                let mut guard = lock(state);
                let worker = &mut *guard;
                contact_update_events(&jid, &update.action, &mut worker.names, &mut worker.appstate)
            };
            for mapped_event in mapped {
                if !emit(events, wake, logger, mapped_event).await {
                    return;
                }
            }
        }
        Event::ContactUpdated(update) => {
            let jid = update.jid.to_non_ad();
            lookup_and_emit_avatar(client, &jid, events, wake, logger).await;
        }
        Event::PinUpdate(update) => {
            let jid = update.jid.to_non_ad().to_string();
            let mapped = {
                let mut guard = lock(state);
                let worker = &mut *guard;
                pin_update_events(&jid, &update.action, &worker.names, &mut worker.appstate)
            };
            for mapped_event in mapped {
                if !emit(events, wake, logger, mapped_event).await {
                    return;
                }
            }
        }
        Event::MuteUpdate(update) => {
            let jid = update.jid.to_non_ad().to_string();
            let mapped = {
                let mut guard = lock(state);
                let worker = &mut *guard;
                mute_update_events(&jid, &update.action, &worker.names, &mut worker.appstate)
            };
            for mapped_event in mapped {
                if !emit(events, wake, logger, mapped_event).await {
                    return;
                }
            }
        }
        Event::ArchiveUpdate(update) => {
            let jid = update.jid.to_non_ad().to_string();
            let mapped = {
                let mut guard = lock(state);
                let worker = &mut *guard;
                archive_update_events(&jid, &update.action, &worker.names, &mut worker.appstate)
            };
            for mapped_event in mapped {
                if !emit(events, wake, logger, mapped_event).await {
                    return;
                }
            }
        }
        Event::Messages(batch) => {
            let mut has_key_share = false;
            let mut mapped_all = Vec::new();
            {
                let mut guard = lock(state);
                let worker = &mut *guard;
                for inbound in batch.iter() {
                    let InboundMessage { message, info, .. } = inbound;
                    if message
                        .protocol_message
                        .as_option()
                        .and_then(|proto| proto.app_state_sync_key_share.as_option())
                        .is_some()
                    {
                        has_key_share = true;
                    }
                    let jid = info.source.chat.to_string();
                    let from_me = info.source.is_from_me;
                    let sender = info.source.sender.to_string();
                    let push = info.push_name.to_string();
                    let content = content_of(message);
                    let id = info.id.as_str();
                    let timestamp_ms = info.timestamp.as_millis();
                    if !push.is_empty() && !from_me {
                        worker.names.remember_push(&sender, &push);
                    }
                    worker.appstate.mark_room(&jid);
                    let room_id = RoomId::new(jid.clone());
                    worker
                        .history
                        .record_message(&room_id, id, from_me, timestamp_ms);
                    mapped_all.extend(live_message_events(
                        &jid,
                        id,
                        timestamp_ms,
                        from_me,
                        &sender,
                        &push,
                        content,
                        &worker.names,
                    ));
                    if let Some(media) = extract_media_ref(message, &jid, id) {
                        mapped_all.push(ProviderEvent::MediaUpserted { media });
                    }
                }
            }
            if has_key_share {
                spawn_after_connect(client, shared, None, true);
            }
            for mapped_event in mapped_all {
                if !emit(events, wake, logger, mapped_event).await {
                    return;
                }
            }
        }
        Event::Receipt(receipt) => {
            let Some(status) = receipt_status(&receipt.r#type) else {
                return;
            };
            let room = RoomId::new(receipt.source.chat.to_string());
            for id in &receipt.message_ids {
                if !emit(
                    events,
                    wake,
                    logger,
                    ProviderEvent::MessageStatusUpdated {
                        platform: Platform::WhatsApp,
                        room_id: room.clone(),
                        message_id: MessageId::new(id.to_string()),
                        status,
                    },
                )
                .await
                {
                    return;
                }
            }
        }
        Event::ChatPresence(update) => {
            let is_typing = matches!(
                update.state,
                ChatActivity::Typing | ChatActivity::RecordingAudio
            );
            let room = RoomId::new(update.source.chat.to_string());
            let sender = update.source.sender.to_string();
            let name = {
                let guard = lock(state);
                sender_label(&guard.names, &sender, "", false)
            };
            let _ = emit(
                events,
                wake,
                logger,
                ProviderEvent::Typing {
                    platform: Platform::WhatsApp,
                    room_id: room,
                    is_typing,
                    name: Some(name),
                },
            )
            .await;
        }
        Event::HistorySync(lazy) => {
            let progress = lazy.progress().unwrap_or(0);
            let Some(history) = lazy.get() else {
                emit_sync(events, wake, logger, sync_watch, SyncPhase::Error, 0, None).await;
                return;
            };
            let is_on_demand =
                history.sync_type == wa::history_sync::HistorySyncType::ON_DEMAND;
            let (mapped, settled, complete) = {
                let mut guard = lock(state);
                let worker = &mut *guard;
                let batch = history_sync_batch(history, &mut worker.names, &mut worker.window);
                for jid in &batch.rooms {
                    worker.appstate.mark_room(jid);
                }
                for (room, id, from_me, ts) in &batch.cursors {
                    worker.history.record_message(room, id, *from_me, *ts);
                }
                let settled = if is_on_demand {
                    worker.history.settle_on_demand(&batch.row_counts)
                } else {
                    Vec::new()
                };
                (
                    batch.events,
                    settled,
                    worker.window.complete_with(progress),
                )
            };
            for mapped_event in mapped {
                if !emit(events, wake, logger, mapped_event).await {
                    return;
                }
            }
            for done_event in settled {
                if !emit(events, wake, logger, done_event).await {
                    return;
                }
            }
            if !is_on_demand {
                if complete {
                    emit_sync(
                        events,
                        wake,
                        logger,
                        sync_watch,
                        SyncPhase::UpToDate,
                        100,
                        Some(100),
                    )
                    .await;
                } else {
                    emit_sync(
                        events,
                        wake,
                        logger,
                        sync_watch,
                        SyncPhase::Syncing,
                        progress.min(100),
                        Some(100),
                    )
                    .await;
                }
            }
        }
        Event::GroupUpdate(update) => {
            if let GroupNotificationAction::Subject { subject, .. } = &*update.action {
                let subject = subject.trim();
                if !subject.is_empty() {
                    let jid = update.group_jid.to_string();
                    let event = {
                        let mut guard = lock(state);
                        let worker = &mut *guard;
                        group_room_event(&jid, subject, &mut worker.names, &mut worker.appstate)
                    };
                    if let Some(event) = event {
                        let _ = emit(events, wake, logger, event).await;
                    }
                }
            }
        }
        Event::PictureUpdate(update) => {
            let jid = update.jid.to_non_ad();
            let owner = RoomId::new(jid.to_string());
            if update.removed {
                let _ = emit(
                    events,
                    wake,
                    logger,
                    ProviderEvent::AvatarUpserted {
                        platform: Platform::WhatsApp,
                        owner,
                        avatar: None,
                    },
                )
                .await;
            } else {
                lookup_and_emit_avatar(client, &jid, events, wake, logger).await;
            }
        }
        _ => {}
    }
}

async fn lookup_and_emit_avatar(
    client: &Client,
    jid: &Jid,
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    logger: &NativeLogger,
) {
    let bare = jid.to_non_ad();
    let owner = RoomId::new(bare.to_string());
    let target = if bare.is_group() {
        ProfilePictureTarget::Group(&bare)
    } else {
        ProfilePictureTarget::Contact(&bare)
    };
    let request = ProfilePictureRequest::new(target, ProfilePictureType::Preview);
    if let Ok(outcome) = client.pictures().lookup(request).await
        && let Some(event) = avatar_event_from_lookup(&owner, &outcome)
    {
        let _ = emit(events, wake, logger, event).await;
    }
}

/// One command against the live client. Returns a terminal transition when the
/// run loop should tear down the session (re-link or explicit sign-out).
async fn dispatch(
    command: WhatsAppCommand,
    client: &Arc<Client>,
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    state: &Arc<Mutex<WorkerState>>,
    logger: &NativeLogger,
) -> Option<TerminalReason> {
    match command {
        WhatsAppCommand::SendText {
            room,
            text,
            reply_to,
            req_id,
        } => {
            let Ok(jid) = room.as_str().parse::<Jid>() else {
                let _ = emit(events, wake, logger, send_failed_event(&room, &req_id)).await;
                return None;
            };
            let message = build_send_message(&text, reply_to.as_ref());
            match client.send_message(jid, message).await {
                Ok(result) => {
                    let _ = emit(
                        events,
                        wake,
                        logger,
                        send_ack_event(&room, &req_id, result.message_id.as_str(), &text),
                    )
                    .await;
                }
                Err(error) => {
                    logger.line(&format!("whatsapp send failed: {error}"));
                    let _ = emit(events, wake, logger, send_failed_event(&room, &req_id)).await;
                }
            }
        }
        WhatsAppCommand::SendFile { room, path, req_id } => {
            let event = send_file_with_client(client, &room, &path, &req_id, now_ms()).await;
            let _ = emit(events, wake, logger, event).await;
        }
        WhatsAppCommand::MarkRead { room } => {
            let Ok(jid) = room.as_str().parse::<Jid>() else {
                return None;
            };
            // Whole-chat read: the opened room's unread badge is local state;
            // the server side is "this chat is read", not one message id.
            if let Err(error) = client.chat_actions().mark_chat_as_read(&jid, true, None).await {
                logger.line(&format!("whatsapp mark_read failed: {error}"));
            }
        }
        WhatsAppCommand::FetchHistory {
            room,
            before: _,
            limit,
        } => {
            let Ok(jid) = room.as_str().parse::<Jid>() else {
                let _ = emit(events, wake, logger, settle_event(room, 0)).await;
                return None;
            };
            let plan = lock(state).history.begin_fetch(&room, now_ms());
            match plan {
                FetchPlan::SettleZero => {
                    let _ = emit(events, wake, logger, settle_event(room, 0)).await;
                }
                FetchPlan::Request(cursor) => {
                    let count = i32::try_from(limit.clamp(1, 100)).unwrap_or(50);
                    if let Err(error) = client
                        .fetch_message_history(
                            &jid,
                            &cursor.id,
                            cursor.from_me,
                            cursor.timestamp_ms,
                            count,
                        )
                        .await
                    {
                        logger.line(&format!("whatsapp fetch_message_history failed: {error}"));
                        let done = { lock(state).history.fail_pending(&room) };
                        if let Some(done) = done {
                            let _ = emit(events, wake, logger, done).await;
                        }
                    }
                }
            }
        }
        WhatsAppCommand::Typing { room, typing } => {
            let Ok(jid) = room.as_str().parse::<Jid>() else {
                return None;
            };
            let result = if typing {
                client.chatstate().send_composing(&jid).await
            } else {
                client.chatstate().send_paused(&jid).await
            };
            // A dropped typing action is invisible; the UI throttle re-fires.
            let _ = result;
        }
        WhatsAppCommand::FetchAvatar { owner } => {
            if let Ok(jid) = owner.as_str().parse::<Jid>() {
                let client = Arc::clone(client);
                let events = events.clone();
                let wake = Arc::clone(wake);
                let logger = logger.clone();
                tokio::spawn(async move {
                    lookup_and_emit_avatar(&client, &jid, &events, &wake, &logger).await;
                });
            }
        }
        WhatsAppCommand::Relink => return Some(TerminalReason::Relink),
        WhatsAppCommand::SignOut => return Some(TerminalReason::SignOut),
    }
    None
}

async fn perform_client_logout(client: &Arc<Client>, logger: &NativeLogger) -> bool {
    match tokio::time::timeout(LOGOUT_TIMEOUT, client.logout()).await {
        Ok(report) => matches!(report.deregistration, DeregistrationOutcome::Confirmed),
        Err(_) => {
            logger.line("whatsapp logout timed out after 15s");
            false
        }
    }
}

/// One Bot build: ordered delivery, the shared handler, the SQLite session.
async fn build_bot(
    session_path: &Path,
    shared: HandlerShared,
) -> Result<BotHandle, WhatsAppError> {
    let store = SqliteStore::open(session_path.to_string_lossy().as_ref())
        .await
        .map_err(|error| WhatsAppError::Store(error.to_string()))?;
    let bot = Bot::builder()
        .with_backend(store)
        // Ordered delivery keeps room-upserted before its messages, like the
        // sidecar's single stdout stream.
        .with_event_delivery(EventDelivery::Ordered {
            capacity: CHANNEL_CAPACITY,
        })
        .on_event(move |event: Arc<Event>, client: Arc<Client>| {
            let shared = shared.clone();
            async move { handle_event(event, &client, &shared).await }
        })
        .build()
        .await
        .map_err(|error| WhatsAppError::Client(error.to_string()))?;
    Ok(bot.spawn())
}

fn remove_session_files(session_path: &Path) {
    for path in [
        session_path.to_path_buf(),
        session_path.with_extension("sqlite-wal"),
        session_path.with_extension("sqlite-shm"),
    ] {
        let _ = std::fs::remove_file(&path);
    }
}

/// Drive the provider until the UI drops its handle or signs out cleanly.
pub async fn run(
    config: WhatsAppConfig,
    events: mpsc::Sender<ProviderEvent>,
    commands: mpsc::Receiver<WhatsAppCommand>,
    wake: Wake,
) -> Result<(), WhatsAppError> {
    run_with_fetcher(config, events, commands, wake, None).await
}

/// Drive the provider with an optional `WhatsAppFetcherHandle` shared with
/// `chat_core::MediaService`.
pub async fn run_with_fetcher(
    config: WhatsAppConfig,
    events: mpsc::Sender<ProviderEvent>,
    mut commands: mpsc::Receiver<WhatsAppCommand>,
    wake: Wake,
    fetcher: Option<WhatsAppFetcherHandle>,
) -> Result<(), WhatsAppError> {
    if let Some(parent) = config.session_path().parent() {
        std::fs::create_dir_all(parent).map_err(|error| WhatsAppError::Io(error.to_string()))?;
    }
    let logger = NativeLogger::open(config.logs_dir.as_deref());
    let session_path = config.session_path();
    let restored = std::fs::metadata(&session_path)
        .map(|meta| meta.len() > 0)
        .unwrap_or(false);

    let sync_watch = Arc::new(SyncWatch::from_process_env());
    let _watchdog = spawn_sync_watchdog(
        Arc::clone(&sync_watch),
        events.clone(),
        Arc::clone(&wake),
    );
    let state = Arc::new(Mutex::new(WorkerState {
        names: NameBook::default(),
        window: HistoryWindow::default(),
        appstate: AppStateTracker::default(),
        history: HistoryFetchTracker::default(),
        restored,
        fresh_pairing: false,
    }));
    let (terminal_tx, mut terminal_rx) = mpsc::channel(4);
    let shared = HandlerShared {
        events: events.clone(),
        wake: wake.clone(),
        state: state.clone(),
        terminal: terminal_tx.clone(),
        logger: logger.clone(),
        sync_watch: Arc::clone(&sync_watch),
    };

    let mut handle = build_bot(&session_path, shared).await?;
    let mut client = handle.client();
    let runtime_handle = tokio::runtime::Handle::current();
    if let Some(fetcher) = fetcher.as_ref() {
        fetcher.set(Arc::clone(&client), runtime_handle.clone());
    }
    emit_start(&events, &wake, &logger, &sync_watch, restored).await;

    let mut sweep_interval = tokio::time::interval(Duration::from_secs(1));
    sweep_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        let terminal = tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else {
                    if let Some(fetcher) = fetcher.as_ref() {
                        fetcher.clear();
                    }
                    sync_watch.stop();
                    let _ = handle.shutdown().await;
                    return Ok(());
                };
                dispatch(command, &client, &events, &wake, &state, &logger).await
            }
            reason = terminal_rx.recv() => reason,
            _ = sweep_interval.tick() => {
                let expired = {
                    let mut guard = lock(&state);
                    if guard.history.has_pending() {
                        guard.history.sweep_expired(now_ms())
                    } else {
                        Vec::new()
                    }
                };
                for done in expired {
                    let _ = emit(&events, &wake, &logger, done).await;
                }
                None
            }
        };
        let Some(reason) = terminal else {
            continue;
        };
        logger.line(&format!("whatsapp session terminal: {reason:?}"));
        if let Some(fetcher) = fetcher.as_ref() {
            fetcher.clear();
        }
        sync_watch.disconnected();

        let deregistered = match reason {
            TerminalReason::Relink | TerminalReason::SignOut => {
                perform_client_logout(&client, &logger).await
            }
            TerminalReason::LoggedOut | TerminalReason::QrExhausted => true,
        };
        let _ = handle.shutdown().await;

        let settled = {
            let mut guard = lock(&state);
            let settled = guard.history.sweep_expired(i64::MAX);
            guard.window = HistoryWindow::default();
            guard.appstate.reset();
            guard.history.clear();
            guard.restored = false;
            guard.fresh_pairing = false;
            settled
        };
        for done in settled {
            let _ = emit(&events, &wake, &logger, done).await;
        }

        match reason {
            TerminalReason::SignOut => {
                let (notice, next) = apply_relink_cleanup(&session_path, deregistered, false);
                if let Some(notice) = notice {
                    let _ = emit(&events, &wake, &logger, notice).await;
                }
                emit_auth(&events, &wake, &logger, next, None).await;
                sync_watch.stop();
                return Ok(());
            }
            TerminalReason::Relink => {
                let (notice, next) = apply_relink_cleanup(&session_path, deregistered, true);
                if let Some(notice) = notice {
                    let _ = emit(&events, &wake, &logger, notice).await;
                }
                handle = build_bot(
                    &session_path,
                    shared_for(&events, &wake, &state, terminal_tx.clone(), &logger, &sync_watch),
                )
                .await?;
                client = handle.client();
                if let Some(fetcher) = fetcher.as_ref() {
                    fetcher.set(Arc::clone(&client), runtime_handle.clone());
                }
                emit_auth(&events, &wake, &logger, next, None).await;
                emit_sync(&events, &wake, &logger, &sync_watch, SyncPhase::Connecting, 0, None)
                    .await;
            }
            TerminalReason::LoggedOut | TerminalReason::QrExhausted => {
                if reason == TerminalReason::LoggedOut {
                    remove_session_files(&session_path);
                }
                handle = build_bot(
                    &session_path,
                    shared_for(&events, &wake, &state, terminal_tx.clone(), &logger, &sync_watch),
                )
                .await?;
                client = handle.client();
                if let Some(fetcher) = fetcher.as_ref() {
                    fetcher.set(Arc::clone(&client), runtime_handle.clone());
                }
                emit_start(&events, &wake, &logger, &sync_watch, false).await;
            }
        }
    }
}

fn shared_for(
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    state: &Arc<Mutex<WorkerState>>,
    terminal: mpsc::Sender<TerminalReason>,
    logger: &NativeLogger,
    sync_watch: &Arc<SyncWatch>,
) -> HandlerShared {
    HandlerShared {
        events: events.clone(),
        wake: wake.clone(),
        state: state.clone(),
        terminal,
        logger: logger.clone(),
        sync_watch: Arc::clone(sync_watch),
    }
}