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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerKind {
    User,
    Group,
    Channel,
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
    content: MessageContent,
    status: MessageStatus,
    /// Attachment metadata, separate from `MessageContent` so media can evolve
    /// without reshaping the payload (T-32). Boxed so `UnifiedMessage` keeps a
    /// small footprint; additive: old rows decode as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    media: Option<Box<MediaRef>>,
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
            content,
            status: MessageStatus::Sending,
            media: None,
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
        content: MessageContent,
        status: MessageStatus,
        media: Option<MediaRef>,
    ) -> Self {
        Self {
            platform,
            room_id,
            id,
            timestamp,
            is_from_me,
            sender_name,
            content,
            status,
            media: media.map(Box::new),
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

    pub fn content(&self) -> &MessageContent {
        &self.content
    }

    pub fn status(&self) -> MessageStatus {
        self.status
    }

    pub fn media(&self) -> Option<&MediaRef> {
        self.media.as_deref()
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

    /// L2: only payload fields follow a re-delivered event; status is never
    /// overwritten here, so it can only move through `advance_status`.
    pub(crate) fn refresh_content(
        &mut self,
        content: MessageContent,
        timestamp: i64,
        sender_name: Option<String>,
    ) {
        self.content = content;
        self.timestamp = timestamp;
        // A later delivery may resolve a better name; never erase one.
        if sender_name.is_some() {
            self.sender_name = sender_name;
        }
    }

    /// L1: only advance through the total transition function. Late events that
    /// would regress the status are ignored by `transition_status`.
    pub fn advance_status(&mut self, next: MessageStatus) -> MessageStatus {
        self.status = transition_status(self.status, next);
        self.status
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
