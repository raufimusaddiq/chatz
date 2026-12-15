//! Domain types. Every identifier is owned (`Arc<str>`) so `AppState` never
//! holds borrows into provider buffers or the SQLite cursor.

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::media::MediaRef;

/// Immutable room identifier. A newtype so a `RoomId` can never be passed where
/// a `MessageId` is expected.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RoomId(Arc<str>);

impl RoomId {
    pub fn new(value: impl Into<Arc<str>>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RoomId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for RoomId {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for RoomId {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

/// Immutable message identifier, newtyped for the same reason as [`RoomId`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MessageId(Arc<str>);

impl MessageId {
    pub fn new(value: impl Into<Arc<str>>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for MessageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for MessageId {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for MessageId {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

/// Chat network a room / message belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Telegram,
    #[serde(rename = "whats_app")]
    WhatsApp,
    Instagram,
    Messenger,
    Slack,
}

impl Platform {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Telegram => "telegram",
            Self::WhatsApp => "whats_app",
            Self::Instagram => "instagram",
            Self::Messenger => "messenger",
            Self::Slack => "slack",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "telegram" => Some(Self::Telegram),
            "whats_app" => Some(Self::WhatsApp),
            "instagram" => Some(Self::Instagram),
            "messenger" => Some(Self::Messenger),
            "slack" => Some(Self::Slack),
            _ => None,
        }
    }
}

/// Kind of a Telegram peer: a person, a group, or a broadcast channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerKind {
    #[default]
    User,
    Group,
    Channel,
}

impl PeerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Group => "group",
            Self::Channel => "channel",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "user" => Some(Self::User),
            "group" => Some(Self::Group),
            "channel" => Some(Self::Channel),
            _ => None,
        }
    }
}

/// L1 status lattice. Mirrors `MsgStatus` in `spec/LAWS.bend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageStatus {
    Sending,
    Sent,
    Delivered,
    Read,
    Failed,
}

impl MessageStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sending => "sending",
            Self::Sent => "sent",
            Self::Delivered => "delivered",
            Self::Read => "read",
            Self::Failed => "failed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "sending" => Some(Self::Sending),
            "sent" => Some(Self::Sent),
            "delivered" => Some(Self::Delivered),
            "read" => Some(Self::Read),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// Payload of a chat message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageContent {
    Text(String),
    Image {
        url: String,
    },
    File {
        name: String,
        /// Bytes when the provider reports it; 0 means unknown.
        #[serde(default)]
        size: u64,
        /// T-29: the local file a document send came from, kept so a Failed
        /// file row can retry (and survive a restart). `None` for provider
        /// history rows.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    Sticker {
        url: String,
    },
    Voice {
        name: String,
        /// Bytes when the provider reports it; 0 means unknown.
        #[serde(default)]
        size: u64,
    },
    Unsupported,
}

impl MessageContent {
    /// Text indexed by FTS5; non-text payloads are not full-text searchable.
    pub(crate) fn search_text(&self) -> &str {
        match self {
            Self::Text(body) => body,
            Self::Image { .. }
            | Self::File { .. }
            | Self::Sticker { .. }
            | Self::Voice { .. }
            | Self::Unsupported => "",
        }
    }
}

/// Metadata for a chat room.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Room {
    pub id: RoomId,
    pub platform: Platform,
    pub name: String,
}

/// One message in the unified inbox.
///
/// L1 is enforced structurally: `status` is private and [`Self::advance_status`]
/// is the only mutator, mirroring `transition_status` in `spec/LAWS.bend`.
/// The fields are read-only through accessors.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnifiedMessage {
    platform: Platform,
    room_id: RoomId,
    id: MessageId,
    timestamp: i64,
    is_from_me: bool,
    /// Human sender name resolved by the provider (group participant or
    /// contact push name). Never a raw JID in the UI; `None` when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sender_name: Option<String>,
    /// T-47: stable sender identifier (user peer id / JID / Slack user id)
    /// used to look up the sender's avatar. `None` when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sender_id: Option<RoomId>,
    /// T-29 review round 2: the offline threading id (otid) an own-message
    /// echo carries, when the provider exposes one. The sidecar stamps it on
    /// BOTH the ack and the echo, so the app correlates a send with its real
    /// server id even when the ack invents a temporary one. Session-scoped:
    /// never persisted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    otid: Option<MessageId>,
    content: MessageContent,
    status: MessageStatus,
    /// Attachment metadata, separate from `MessageContent` so media can evolve
    /// without reshaping the payload (T-32). Boxed so `UnifiedMessage` keeps a
    /// small footprint; additive: old rows decode as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    media: Option<Box<MediaRef>>,
    /// Item 9: emoji reactions on this message, newest first. Persisted with
    /// the row and synced by providers; the only mutator is the pure
    /// `apply_reaction` rule routed through [`UnifiedMessage::set_reactions`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reactions: Vec<String>,
}

impl UnifiedMessage {
    pub fn new(
        platform: Platform,
        room_id: RoomId,
        id: MessageId,
        timestamp: i64,
        is_from_me: bool,
        content: MessageContent,
    ) -> Self {
        Self {
            platform,
            room_id,
            id,
            timestamp,
            is_from_me,
            sender_name: None,
            sender_id: None,
            otid: None,
            content,
            status: MessageStatus::Sending,
            media: None,
            reactions: Vec::new(),
        }
    }

    /// Used by the store when rebuilding a message from SQLite. Not part of the
    /// public mutation surface, so callers outside this crate cannot jump a
    /// message to an arbitrary status.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn restore(
        platform: Platform,
        room_id: RoomId,
        id: MessageId,
        timestamp: i64,
        is_from_me: bool,
        sender_name: Option<String>,
        sender_id: Option<RoomId>,
        content: MessageContent,
        status: MessageStatus,
        media: Option<MediaRef>,
        reactions: Vec<String>,
    ) -> Self {
        Self {
            platform,
            room_id,
            id,
            timestamp,
            is_from_me,
            sender_name,
            sender_id,
            otid: None,
            content,
            status,
            media: media.map(Box::new),
            reactions,
        }
    }

    pub fn platform(&self) -> Platform {
        self.platform
    }

    pub fn room_id(&self) -> &RoomId {
        &self.room_id
    }

    pub fn id(&self) -> &MessageId {
        &self.id
    }

    pub fn timestamp(&self) -> i64 {
        self.timestamp
    }

    pub fn is_from_me(&self) -> bool {
        self.is_from_me
    }

    pub fn sender_name(&self) -> Option<&str> {
        self.sender_name.as_deref()
    }

    /// T-47: provider-scoped sender identifier for avatar lookup.
    pub fn sender_id(&self) -> Option<&RoomId> {
        self.sender_id.as_ref()
    }

    /// T-29 review round 2: the otid of an own-message echo, when the provider
    /// exposed one (session-scoped, never persisted).
    pub fn otid(&self) -> Option<&MessageId> {
        self.otid.as_ref()
    }

    /// Sets the otid on a freshly built echo message. `None` keeps the
    /// existing value (same rule as `set_sender_name`).
    pub fn set_otid(&mut self, otid: Option<MessageId>) {
        if otid.is_some() {
            self.otid = otid;
        }
    }

    pub fn content(&self) -> &MessageContent {
        &self.content
    }

    pub fn status(&self) -> MessageStatus {
        self.status
    }

    pub fn media(&self) -> Option<&MediaRef> {
        self.media.as_deref()
    }

    /// Item 9: the emoji reactions on this message, newest first.
    pub fn reactions(&self) -> &[String] {
        &self.reactions
    }

    /// Item 9: replaces the reaction set. Providers seed it from their
    /// payload; the reducer routes it through the pure `apply_reaction`
    /// rule, so every writer applies the same dedup/remove semantics.
    pub fn set_reactions(&mut self, reactions: Vec<String>) {
        self.reactions = reactions;
    }

    /// Attaches (or clears) the attachment metadata. Media never changes the
    /// status lattice or ordering, so this is a plain payload operation.
    pub fn set_media(&mut self, media: Option<MediaRef>) {
        self.media = media.map(Box::new);
    }

    /// Set the provider-resolved sender name on a freshly built message.
    /// `None`/empty keeps the existing value (same rule as `refresh_content`).
    pub fn set_sender_name(&mut self, sender_name: Option<String>) {
        if sender_name.is_some() {
            self.sender_name = sender_name;
        }
    }

    /// T-47: set the sender id for avatar lookup. `None` keeps the existing
    /// value.
    pub fn set_sender_id(&mut self, sender_id: Option<RoomId>) {
        if sender_id.is_some() {
            self.sender_id = sender_id;
        }
    }

    /// L2: only payload fields follow a re-delivered event; status is never
    /// overwritten here, so it can only move through `advance_status`.
    pub(crate) fn refresh_content(
        &mut self,
        content: MessageContent,
        timestamp: i64,
        sender_name: Option<String>,
        sender_id: Option<RoomId>,
        reactions: Vec<String>,
    ) {
        self.content = content;
        self.timestamp = timestamp;
        // A later delivery may resolve a better name; never erase one.
        if sender_name.is_some() {
            self.sender_name = sender_name;
        }
        if sender_id.is_some() {
            self.sender_id = sender_id;
        }
        // Item 9: same rule as the store's reactions CASE — a non-empty
        // server set refreshes the row; an empty payload never erases one.
        if !reactions.is_empty() {
            self.reactions = reactions;
        }
    }

    /// L1: only advance through the total transition function. Late events that
    /// would regress the status are ignored by `transition_status`.
    pub fn advance_status(&mut self, next: MessageStatus) -> MessageStatus {
        self.status = transition_status(self.status, next);
        self.status
    }

    /// T-29: retry a Failed row: Failed -> Sending under the same id. Only the
    /// pure `retry_send` moves the status, so a non-Failed row is untouched
    /// (law `retry_only_from_failed`).
    pub fn retry(&mut self) {
        self.status = retry_send(self.status);
    }

    /// T-29: the store delete/replace guard for a re-delivered write of the
    /// same key: a non-failed stored row survives; a Failed row is replaced
    /// (laws `send_row_replace_guard_holds`, `send_row_replace_failed_replaced`).
    pub(crate) fn replace_status(&mut self, incoming: MessageStatus) {
        self.status = send_row_replace(self.status, incoming);
    }
}

/// T-29 review: the local send id: `local-<launch nonce>-<seq>`. The launch
/// nonce (wall clock at startup) keeps ids unique across restarts; the
/// sequence keeps them unique within a launch, so a fresh id never equals a
/// persisted one. Mirrors `local_id` in `spec/LAWS.bend`.
///
/// LAW: send_local_id_unique
/// LAW: send_local_id_seq_unique
/// LAW: send_local_id_random_unique
pub fn local_id(launch: i64, seq: u64, nonce: u64) -> MessageId {
    MessageId::new(format!("local-{launch}-{seq}-{nonce}"))
}

/// The status a fresh local send row starts with: Sending. Mirrors
/// `send_row_start` in `spec/LAWS.bend`.
///
/// LAW: send_local_row_sending
fn send_row_start() -> MessageStatus {
    MessageStatus::Sending
}

/// Whether a local send row is from me: always. Mirrors `send_row_mine`.
///
/// LAW: send_local_row_mine
fn send_row_mine() -> bool {
    true
}

/// Builds the optimistic local row of one send: from me, status Sending,
/// keyed by the client-generated local id. Called by the UI on every send
/// before the provider is asked (T-29 send pipeline).
///
/// The two `send_local_row_*` laws are this constructor's two facts: the row
/// starts Sending and it is always from me.
pub fn local_send_message(
    platform: Platform,
    room_id: RoomId,
    id: MessageId,
    timestamp: i64,
    content: MessageContent,
) -> UnifiedMessage {
    UnifiedMessage::new(
        platform,
        room_id,
        id,
        timestamp,
        send_row_mine(),
        content,
    )
    .with_status(send_row_start())
}

impl UnifiedMessage {
    /// Applies an explicit starting status (the send pipeline's only entry).
    fn with_status(mut self, status: MessageStatus) -> Self {
        self.status = status;
        self
    }
}

/// What a send timeout does to a row: an unacked (Sending) row becomes
/// Failed; an already-settled row is never moved. Mirrors
/// `send_timeout_settle` in `spec/LAWS.bend`.
///
/// LAW: send_timeout_fails
/// LAW: send_timeout_settled_untouched
pub fn send_timeout_settle(status: MessageStatus) -> MessageStatus {
    match status {
        MessageStatus::Sending => MessageStatus::Failed,
        settled => settled,
    }
}

/// Retry: only a Failed row moves (Failed -> Sending); every other status is
/// ignored. Mirrors `retry_send` in `spec/LAWS.bend`.
///
/// LAW: retry_only_from_failed
/// LAW: retry_non_failed_ignored
pub fn retry_send(status: MessageStatus) -> MessageStatus {
    match status {
        MessageStatus::Failed => MessageStatus::Sending,
        other => other,
    }
}

/// The store delete/replace guard: when a row with the same key already
/// exists, a non-failed stored row survives a re-delivered write; a Failed
/// row is replaced. Mirrors `send_row_replace` in `spec/LAWS.bend`.
///
/// LAW: send_row_replace_guard_holds
/// LAW: send_row_replace_failed_replaced
pub fn send_row_replace(stored: MessageStatus, incoming: MessageStatus) -> MessageStatus {
    match stored {
        MessageStatus::Failed => incoming,
        other => other,
    }
}

/// Total, monotonic status transition. One-to-one with `transition_status` in
/// `spec/LAWS.bend` and its L1 predicates.
///
/// LAW: status_read_terminal
/// LAW: status_failed_terminal
/// LAW: status_sending_progresses
/// LAW: status_sent_no_regress
/// LAW: status_delivered_no_regress
/// LAW: status_sent_to_delivered
/// LAW: status_delivered_to_read
/// LAW: send_failure_marks_failed
pub fn transition_status(current: MessageStatus, next: MessageStatus) -> MessageStatus {
    match current {
        // Terminal states ignore everything.
        MessageStatus::Read | MessageStatus::Failed => current,
        // A fresh send may move to any state, including failed.
        MessageStatus::Sending => next,
        MessageStatus::Sent => match next {
            MessageStatus::Delivered => MessageStatus::Delivered,
            MessageStatus::Read => MessageStatus::Read,
            // Sending / Sent / Failed would be regressions or illegal jumps.
            MessageStatus::Sending | MessageStatus::Sent | MessageStatus::Failed => {
                MessageStatus::Sent
            }
        },
        MessageStatus::Delivered => match next {
            MessageStatus::Read => MessageStatus::Read,
            MessageStatus::Sending
            | MessageStatus::Sent
            | MessageStatus::Delivered
            | MessageStatus::Failed => MessageStatus::Delivered,
        },
    }
}

/// Item 9: the pure reaction-set rule, 1-to-1 with `apply_reaction` in
/// `spec/LAWS.bend`: filter every occurrence of the emoji out of the list
/// (order kept), then place it first when `present` is true. Add is
/// idempotent and deduplicated; remove is idempotent; the last event for an
/// emoji always decides, so remote sync converges in any order. The
/// complement (`present` flipped) is the failure rollback: the UI re-applies
/// it when the provider refuses, restoring the set exactly.
///
/// LAW: reaction_add_absent_adds
/// LAW: reaction_add_dedups
/// LAW: reaction_add_idempotent
/// LAW: reaction_remove_removes
/// LAW: reaction_remove_idempotent
/// LAW: reaction_sync_last_write_wins
/// LAW: reaction_failure_rolls_back
pub fn apply_reaction(current: &[String], emoji: &str, present: bool) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(current.len() + 1);
    for item in current {
        if item != emoji {
            out.push(item.clone());
        }
    }
    if present {
        out.insert(0, emoji.to_owned());
    }
    out
}

/// Item 9: the quick picker's next state for one emoji: membership flipped
/// (true when absent). Mirrors `reaction_next_present` in `spec/LAWS.bend`.
///
/// LAW: reaction_toggle_picks_absent
/// LAW: reaction_toggle_clears_present
pub fn reaction_next_present(current: &[String], emoji: &str) -> bool {
    !current.iter().any(|item| item == emoji)
}
