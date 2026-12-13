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

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use chat_core::{
    AuthState, AvatarRef, ChatProvider, ConnectedToken, CoreError, MessageContent, MessageId,
    MessageStatus, Platform, ProviderEvent, Room, RoomId, SyncPhase, UnifiedMessage,
    preferred_name, url_path_version,
};
use provider_sidecar::logs::redact_log_line;
use tokio::sync::mpsc;
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::stanza::groups::GroupNotificationAction;
use whatsapp_rust::wacore::types::presence::{ChatActivity, ReceiptType};
use whatsapp_rust::wacore_binary::JidExt;
use whatsapp_rust::protobuf::MessageField;
use whatsapp_rust::{
    ProfilePictureLookup, ProfilePictureRequest, ProfilePictureTarget, ProfilePictureType,
};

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

/// One redacted log line. Mirrors the sidecar's rule: no QR payloads, no JID
/// user parts, no keys, no message bodies reach a log.
fn log(line: &str) {
    eprintln!("chatmux: {}", redact_log_line(line));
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
    /// Log the linked device out cleanly: the session is deleted and a fresh
    /// QR follows (the re-link law).
    Logout,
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

/// Session database location: the app data dir, never the repository.
#[derive(Debug, Clone)]
pub struct WhatsAppConfig {
    pub data_dir: PathBuf,
}

impl WhatsAppConfig {
    /// OS data dir: %APPDATA% on Windows, XDG elsewhere; `.chatmux` fallback.
    pub fn load() -> Result<Self, WhatsAppError> {
        Ok(Self {
            data_dir: app_data_dir(),
        })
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
/// message_received / contact_upserted events as live traffic, plus the
/// learned names. Pure: the smoke feeds it a recorded fixture.
pub fn history_sync_events(
    sync: &wa::HistorySync,
    names: &mut NameBook,
    window: &mut HistoryWindow,
) -> Vec<ProviderEvent> {
    let mut events = Vec::new();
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
        }
    }
    window.observe(Some(sync.sync_type));
    events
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

    pub fn logout(&self) -> Result<(), WhatsAppError> {
        self.commands
            .try_send(WhatsAppCommand::Logout)
            .map_err(|_| WhatsAppError::QueueFull)
    }
}

/// L4: sending is impossible without a `ConnectedToken` issued by chat-core.
impl ChatProvider for WhatsAppProvider {
    type Platform = WhatsAppMark;

    // ponytail: file sends and media download stay on the sidecar until T-50
    // proves parity; the picker never opens for this backend.
    const SUPPORTS_FILES: bool = false;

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
        _token: &ConnectedToken<'_, Self::Platform>,
        _room: &RoomId,
        _path: &Path,
    ) -> Result<MessageId, CoreError> {
        Err(CoreError::Provider(String::from(
            "file sends arrive with the T-50 parity pass",
        )))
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

/// Shared worker state behind the event handler: learned names, the history
/// window, and whether this session started restored.
#[derive(Debug, Default)]
struct WorkerState {
    names: NameBook,
    window: HistoryWindow,
    restored: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn emit(events: &mpsc::Sender<ProviderEvent>, wake: &Wake, event: ProviderEvent) -> bool {
    if events.send(event).await.is_err() {
        return false;
    }
    wake();
    true
}

async fn emit_sync(
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    phase: SyncPhase,
    done: u32,
    total: Option<u32>,
) {
    let _ = emit(
        events,
        wake,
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
    state: AuthState,
    detail: Option<&str>,
) {
    let _ = emit(
        events,
        wake,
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
async fn emit_start(events: &mpsc::Sender<ProviderEvent>, wake: &Wake, restored: bool) {
    emit_auth(events, wake, wa_native_auth_start(restored), None).await;
    if restored {
        emit_sync(events, wake, SyncPhase::UpToDate, 100, Some(100)).await;
    } else {
        emit_sync(events, wake, SyncPhase::Connecting, 0, None).await;
    }
}

/// The event handler's shared inputs. One clone per Bot build.
#[derive(Clone)]
struct HandlerShared {
    events: mpsc::Sender<ProviderEvent>,
    wake: Wake,
    state: Arc<Mutex<WorkerState>>,
    /// Signals the run loop that the client went terminal (logged out or
    /// QR refs exhausted): shut it down and build a fresh one.
    terminal: mpsc::Sender<TerminalReason>,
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
}

/// Maps one library event to `ProviderEvent`s and sends them. Runs on the
/// Bot's ordered delivery worker, never on the read loop.
async fn handle_event(event: Arc<Event>, client: &Arc<Client>, shared: &HandlerShared) {
    let HandlerShared {
        events,
        wake,
        state,
        terminal,
    } = shared;
    match &*event {
        Event::PairingQrCode(qr) => {
            // The QR payload rides the AuthChanged detail in memory only;
            // the log path redacts it (log_event drops WaitingForQr detail).
            emit_auth(events, wake, AuthState::WaitingForQr, Some(&qr.code)).await;
        }
        Event::PairSuccess(_) => {
            emit_auth(events, wake, AuthState::Connected, Some("pair_success")).await;
            emit_sync(events, wake, SyncPhase::Connecting, 0, None).await;
        }
        Event::Connected(_) => {
            let restored = lock(state).restored;
            if restored {
                emit_auth(events, wake, AuthState::Connected, Some("restored_session")).await;
                emit_sync(events, wake, SyncPhase::UpToDate, 100, Some(100)).await;
            } else {
                emit_sync(events, wake, SyncPhase::Connecting, 0, None).await;
            }
        }
        Event::Disconnected(_) => {
            emit_auth(events, wake, AuthState::Disconnected, Some("socket disconnected")).await;
        }
        Event::LoggedOut(_) => {
            let _ = terminal.send(TerminalReason::LoggedOut).await;
        }
        Event::PairingQrCodesExhausted(_) => {
            let _ = terminal.send(TerminalReason::QrExhausted).await;
        }
        Event::ClientOutdated(_) => {
            emit_auth(events, wake, AuthState::Error, Some("whatsapp client outdated")).await;
        }
        Event::StreamReplaced(_) => {
            emit_auth(events, wake, AuthState::Error, Some("another device connected")).await;
        }
        Event::Messages(batch) => {
            for inbound in batch.iter() {
                let InboundMessage { message, info, .. } = inbound;
                let jid = info.source.chat.to_string();
                let from_me = info.source.is_from_me;
                let sender = info.source.sender.to_string();
                let push = info.push_name.to_string();
                let content = content_of(message);
                let mapped = {
                    let mut guard = lock(state);
                    if !push.is_empty() && !from_me {
                        guard.names.remember_push(&sender, &push);
                    }
                    live_message_events(
                        &jid,
                        info.id.as_str(),
                        info.timestamp.as_millis(),
                        from_me,
                        &sender,
                        &push,
                        content,
                        &guard.names,
                    )
                };
                for mapped_event in mapped {
                    if !emit(events, wake, mapped_event).await {
                        return;
                    }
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
                emit_sync(events, wake, SyncPhase::Error, 0, None).await;
                return;
            };
            let (mapped, complete) = {
                let mut guard = lock(state);
                let worker = &mut *guard;
                let mapped = history_sync_events(history, &mut worker.names, &mut worker.window);
                (mapped, worker.window.complete_with(progress))
            };
            for mapped_event in mapped {
                if !emit(events, wake, mapped_event).await {
                    return;
                }
            }
            if complete {
                emit_sync(events, wake, SyncPhase::UpToDate, 100, Some(100)).await;
            } else {
                emit_sync(events, wake, SyncPhase::Syncing, progress.min(100), Some(100)).await;
            }
        }
        Event::GroupUpdate(update) => {
            if let GroupNotificationAction::Subject { subject, .. } = &*update.action {
                let subject = subject.trim();
                if !subject.is_empty() {
                    let jid = update.group_jid.to_string();
                    {
                        let mut guard = lock(state);
                        guard.names.remember_push(&jid, subject);
                    }
                    let _ = emit(
                        events,
                        wake,
                        ProviderEvent::RoomUpserted {
                            room: Room {
                                id: RoomId::new(jid),
                                platform: Platform::WhatsApp,
                                name: subject.to_owned(),
                            },
                        },
                    )
                    .await;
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
                    ProviderEvent::AvatarUpserted {
                        platform: Platform::WhatsApp,
                        owner,
                        avatar: None,
                    },
                )
                .await;
            } else {
                lookup_and_emit_avatar(client, &jid, events, wake).await;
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
        let _ = emit(events, wake, event).await;
    }
}

/// One command against the live client.
async fn dispatch(
    command: WhatsAppCommand,
    client: &Arc<Client>,
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
) {
    match command {
        WhatsAppCommand::SendText {
            room,
            text,
            reply_to,
            req_id,
        } => {
            let Ok(jid) = room.as_str().parse::<Jid>() else {
                let _ = emit(events, wake, send_failed_event(&room, &req_id)).await;
                return;
            };
            let message = build_send_message(&text, reply_to.as_ref());
            match client.send_message(jid, message).await {
                Ok(result) => {
                    let _ = emit(
                        events,
                        wake,
                        send_ack_event(&room, &req_id, result.message_id.as_str(), &text),
                    )
                    .await;
                }
                Err(error) => {
                    log(&format!("whatsapp send failed: {error}"));
                    let _ = emit(events, wake, send_failed_event(&room, &req_id)).await;
                }
            }
        }
        WhatsAppCommand::MarkRead { room } => {
            let Ok(jid) = room.as_str().parse::<Jid>() else {
                return;
            };
            // Whole-chat read: the opened room's unread badge is local state;
            // the server side is "this chat is read", not one message id.
            if let Err(error) = client.chat_actions().mark_chat_as_read(&jid, true, None).await {
                log(&format!("whatsapp mark_read failed: {error}"));
            }
        }
        WhatsAppCommand::FetchHistory { room, .. } => {
            // ponytail: on-demand history requests land with T-50; scrolling
            // pages from SQLite today, so the request settles with zero rows.
            let _ = emit(
                events,
                wake,
                ProviderEvent::HistoryFetchDone {
                    platform: Platform::WhatsApp,
                    room_id: room,
                    rows: 0,
                },
            )
            .await;
        }
        WhatsAppCommand::Typing { room, typing } => {
            let Ok(jid) = room.as_str().parse::<Jid>() else {
                return;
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
                tokio::spawn(async move {
                    lookup_and_emit_avatar(&client, &jid, &events, &wake).await;
                });
            }
        }
        WhatsAppCommand::Logout => {
            let _ = client.logout().await;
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

/// Drive the provider until the UI drops its handle. A terminal client
/// (logged out, or QR refs exhausted with no pair code in flight) is shut
/// down and rebuilt fresh, which is how re-link returns to a QR scan.
pub async fn run(
    config: WhatsAppConfig,
    events: mpsc::Sender<ProviderEvent>,
    mut commands: mpsc::Receiver<WhatsAppCommand>,
    wake: Wake,
) -> Result<(), WhatsAppError> {
    if let Some(parent) = config.session_path().parent() {
        std::fs::create_dir_all(parent).map_err(|error| WhatsAppError::Io(error.to_string()))?;
    }
    let session_path = config.session_path();
    let restored = std::fs::metadata(&session_path)
        .map(|meta| meta.len() > 0)
        .unwrap_or(false);

    let state = Arc::new(Mutex::new(WorkerState {
        names: NameBook::default(),
        window: HistoryWindow::default(),
        restored,
    }));
    let (terminal_tx, mut terminal_rx) = mpsc::channel(1);
    let shared = HandlerShared {
        events: events.clone(),
        wake: wake.clone(),
        state: state.clone(),
        terminal: terminal_tx.clone(),
    };

    let mut handle = build_bot(&session_path, shared).await?;
    let mut client = handle.client();
    emit_start(&events, &wake, restored).await;

    loop {
        let terminal = tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else {
                    let _ = handle.shutdown().await;
                    return Ok(());
                };
                dispatch(command, &client, &events, &wake).await;
                None
            }
            reason = terminal_rx.recv() => reason,
        };
        let Some(reason) = terminal else {
            continue;
        };
        log(&format!("whatsapp session terminal: {reason:?}"));
        let _ = handle.shutdown().await;
        if reason == TerminalReason::LoggedOut {
            remove_session_files(&session_path);
        }
        lock(&state).window = HistoryWindow::default();
        lock(&state).restored = false;
        handle = build_bot(
            &session_path,
            shared_for(&events, &wake, &state, terminal_tx.clone()),
        )
        .await?;
        client = handle.client();
        emit_start(&events, &wake, false).await;
    }
}

fn shared_for(
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    state: &Arc<Mutex<WorkerState>>,
    terminal: mpsc::Sender<TerminalReason>,
) -> HandlerShared {
    HandlerShared {
        events: events.clone(),
        wake: wake.clone(),
        state: state.clone(),
        terminal,
    }
}