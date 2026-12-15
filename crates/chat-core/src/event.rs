//! IPC contract. `ProviderEvent` flows Go/Rust providers -> core; `SidecarCommand`
//! flows core -> the Go sidecar. Both are NDJSON-friendly serde enums matching
//! the JSON shapes in BLUEPRINT section 8B.

use serde::{Deserialize, Serialize};
use std::fmt;

use crate::avatar::AvatarRef;
use crate::media::{MediaRef, MediaVariant};
use crate::model::{MessageId, MessageStatus, PeerKind, Platform, Room, RoomId, UnifiedMessage};
use crate::store::{RestoredContact, RestoredRoom};

/// Which way a loaded page moves the RAM window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryShift {
    /// Older page: window shifts toward the past and drops its newest entries.
    Older,
    /// Newer page: window shifts toward now and drops its oldest entries.
    Newer,
    /// Search jump: replace the window with the newest SQLite page.
    JumpToLatest,
}

/// Authentication lifecycle, one value per platform slot (L5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthState {
    #[default]
    Disconnected,
    WaitingForQr,
    WaitingForPhone,
    WaitingForUsername,
    WaitingForCode,
    WaitingForPassword,
    WaitingForCookies,
    Submitting,
    Connected,
    Error,
}

/// User input that advances an auth flow.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthInput {
    Phone(String),
    Code(String),
    Password(String),
}

/// How far a platform's initial history sync has progressed. Shared by every
/// provider so the UI can render one status line. Mirrors `SyncPhase` in
/// `spec/LAWS.bend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncPhase {
    #[default]
    Connecting,
    Syncing,
    UpToDate,
    Error,
}

/// Events emitted by any provider and applied by the single-owner reducer.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProviderEvent {
    AuthChanged {
        platform: Platform,
        state: AuthState,
        /// Optional short diagnostic for an `Error` transition. Never carries
        /// message bodies or key material.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        /// Login flow this event belongs to. The supervisor drops a
        /// SessionCookies/Connected event from a superseded flow.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        flow_id: Option<String>,
    },
    RoomUpserted {
        room: Room,
    },
    /// T-25: one dialog's list metadata, including the provider's server-side
    /// unread count. The room itself still arrives as `RoomUpserted`.
    /// `last_timestamp` is the snapshot watermark: the snapshot replaces the
    /// count only when it is at least the stored one, and a live message at or
    /// behind it does not add again (laws `unread_server_replaces`,
    /// `unread_older_snapshot_ignored`, `unread_live_covered_by_snapshot_no_add`).
    DialogUpserted {
        platform: Platform,
        room_id: RoomId,
        unread: u32,
        pinned: bool,
        archived: bool,
        /// T-34: Unix-ms end of the dialog mute, or `None` when unmuted. A
        /// room with `mute_until > now` keeps a grey row count but adds
        /// nothing to platform/All-chats totals.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mute_until: Option<i64>,
        peer_kind: PeerKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_preview: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_timestamp: Option<i64>,
    },
    /// T-34: a live notification-setting change for one dialog. Only the mute
    /// end changes; unread and archived flags are untouched.
    DialogMuted {
        platform: Platform,
        room_id: RoomId,
        mute_until: Option<i64>,
    },
    MessageReceived {
        message: UnifiedMessage,
    },
    /// Media metadata for a message. Separate from `MessageContent` so T-31 can
    /// evolve media without changing the message payload. The reducer ignores
    /// it (nothing is unread); the store persists it keyed by
    /// `(platform, message_id)`.
    MediaUpserted {
        media: MediaRef,
    },
    MessageStatusUpdated {
        platform: Platform,
        room_id: RoomId,
        message_id: MessageId,
        status: MessageStatus,
    },
    /// T-29: the provider acknowledged one of OUR sends. `req_id` is the
    /// request id returned by `send_text`/`send_file`; `message` carries the
    /// provider's server id. The UI routes it to the optimistic local row by
    /// `req_id` (never by room order) and replaces the local id with the
    /// server id in one reducer step (law `send_ack_replaces_local_id`).
    SendAck {
        platform: Platform,
        room_id: RoomId,
        req_id: MessageId,
        message: UnifiedMessage,
        /// T-29 review round 2: the offline threading id (otid) when the
        /// provider exposes one. The ack and the echo both carry it, so the
        /// app correlates a send with its real server id even when the ack
        /// invents a temporary one (`meta-<otid>` on Instagram/Messenger).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        otid: Option<MessageId>,
    },
    Typing {
        platform: Platform,
        room_id: RoomId,
        is_typing: bool,
        /// T-29: who is typing, when the provider knows (a group member or
        /// the contact). `None` lets the UI fall back to the room name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// A `fetch_history` request settled. `rows` is how many history rows the
    /// provider emitted, so the UI can clear SQLite exhaustion. Providers whose
    /// fetch is a no-op resolve immediately with zero.
    HistoryFetchDone {
        platform: Platform,
        room_id: RoomId,
        #[serde(default)]
        rows: u32,
    },
    /// The password login produced a fresh cookie set. The supervisor persists
    /// it encrypted via the T-8 scheme and never forwards it to the UI.
    SessionCookies {
        platform: Platform,
        cookies: CookieJar,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        flow_id: Option<String>,
    },
    /// L5 fault signal. Scoped to one platform; the reducer touches only that
    /// platform's slot.
    SidecarCrashed {
        platform: Platform,
    },
    /// History sync progress for one platform. `done`/`total` are the
    /// provider's own counters (WhatsApp reports a percentage, so total is
    /// 100). The reducer clamps the phase monotonically per session.
    SyncProgress {
        platform: Platform,
        phase: SyncPhase,
        #[serde(default)]
        done: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total: Option<u32>,
    },
    /// T-33: app-state contact names. Full and push are kept apart so a later
    /// push name never overwrites a full name; the UI resolves
    /// full > push > JID at read time via `preferred_name`.
    ContactUpserted {
        platform: Platform,
        room_id: RoomId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        full_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        push_name: Option<String>,
    },
    /// T-47: a room or sender/contact profile photo reference. `avatar: None`
    /// clears a previously known photo (removed or privacy-hidden).
    AvatarUpserted {
        platform: Platform,
        owner: RoomId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        avatar: Option<AvatarRef>,
    },
    /// T-33: a one-line user-visible notice (e.g. a logout that did not reach
    /// WhatsApp). Never carries message bodies or key material.
    Notice {
        platform: Platform,
        text: String,
    },
    /// Item 9: one emoji reaction changed on a message — a remote sync from
    /// the provider. `present` is the target state (true adds, false
    /// removes); the reducer applies the pure `apply_reaction` rule, so a
    /// duplicated or reordered event converges (law
    /// `reaction_sync_last_write_wins`).
    ReactionChanged {
        platform: Platform,
        room_id: RoomId,
        message_id: MessageId,
        emoji: String,
        present: bool,
    },
}

impl ProviderEvent {
    /// The platform this event belongs to. L5: a supervisor accepts only its
    /// own platform's events, so this is the scope key it checks.
    pub fn platform(&self) -> Platform {
        match self {
            Self::AuthChanged { platform, .. }
            | Self::MessageStatusUpdated { platform, .. }
            | Self::SendAck { platform, .. }
            | Self::Typing { platform, .. }
            | Self::HistoryFetchDone { platform, .. }
            | Self::DialogUpserted { platform, .. }
            | Self::DialogMuted { platform, .. }
            | Self::SessionCookies { platform, .. }
            | Self::SidecarCrashed { platform }
            | Self::SyncProgress { platform, .. }
            | Self::ContactUpserted { platform, .. }
            | Self::AvatarUpserted { platform, .. }
            | Self::Notice { platform, .. }
            | Self::ReactionChanged { platform, .. } => *platform,
            Self::RoomUpserted { room } => room.platform,
            Self::MessageReceived { message } => message.platform(),
            Self::MediaUpserted { media } => media.platform,
        }
    }
}

/// Every input to the single-owner reducer: provider events plus UI-side
/// actions. Keeping one enum means `AppState` has exactly one mutation entry
/// point, so the UI can never reach a setter directly.
#[derive(Debug, Clone)]
pub enum AppAction {
    Provider(ProviderEvent),
    /// L3/L5: the user opened this room. Clears only that platform's unread
    /// counter; never touches the same `RoomId` on another platform.
    RoomOpened {
        platform: Platform,
        room_id: RoomId,
    },
    /// T-34: the user muted or unmuted one room. Muting changes only that
    /// room's contribution to totals; its stored unread count is unchanged.
    RoomMuted {
        platform: Platform,
        room_id: RoomId,
        muted: bool,
    },
    /// Auth UI submitted one factor. `AppState::reduce` runs
    /// `auth::next_auth`, so the waiting-state machine has one mutation path.
    AuthInput {
        platform: Platform,
        input: AuthInput,
    },
    /// A message the store already persisted, with SQLite's answer to "was
    /// this row newly inserted?". Only `is_new_row` may bump unread or toast.
    MessageArrived {
        message: UnifiedMessage,
        is_new_row: bool,
    },
    /// T-29: the optimistic local row of a send. Inserted immediately under
    /// the client-generated local id with status `Sending` (laws
    /// `send_local_row_sending`, `send_local_row_mine`); the provider's
    /// `SendAck` later replaces it with the server row.
    SendLocal {
        message: UnifiedMessage,
    },
    /// T-29: the provider acknowledged a send. The local row's id becomes
    /// the server id in one step (law `send_ack_replaces_local_id`).
    SendAck {
        platform: Platform,
        room_id: RoomId,
        local_id: MessageId,
        message: UnifiedMessage,
    },
    /// T-29: the user retried a Failed row. The row goes Failed -> Sending
    /// under the SAME id (laws `retry_only_from_failed`, `retry_reuses_row`).
    SendRetry {
        platform: Platform,
        room_id: RoomId,
        message_id: MessageId,
    },
    /// T-29 review round 2: the user discarded a failed send. Exactly that
    /// row leaves the room (law `send_discard_drops_row`); the caller also
    /// deletes its SQLite row and its paste temp file.
    RowDiscarded {
        platform: Platform,
        room_id: RoomId,
        message_id: MessageId,
    },
    /// One SQLite page for a room, loaded when the user scrolls up, scrolls
    /// back down, or jumps to latest (BLUEPRINT 7D). History never changes
    /// unread and never duplicates.
    HistoryLoaded {
        platform: Platform,
        room_id: RoomId,
        messages: Vec<UnifiedMessage>,
        shift: HistoryShift,
        /// For `Newer`: no newer SQLite row remains, so the window is AtLatest.
        at_latest: bool,
    },
    /// Settings > Remove data: drops that platform's rooms, messages and unread
    /// from the model and disconnects its slot. Other platforms are untouched
    /// (L5). The caller also purges the matching SQLite rows.
    PlatformPurged {
        platform: Platform,
    },
    /// T-36: startup hydration — every room stored in the rooms table, with
    /// its newest message, restored through the reducer before providers
    /// connect. Provider events applied afterwards merge over it.
    RoomsRestored {
        rooms: Vec<RestoredRoom>,
    },
    /// T-47: startup hydration — persisted contact/sender names and avatars
    /// restored from the contacts table before providers connect.
    ContactsRestored {
        contacts: Vec<RestoredContact>,
    },
    /// Item 9: the user toggled one emoji reaction on a message. The reducer
    /// applies the pure `apply_reaction` rule to the RAM row (add/toggle/
    /// remove, deduplicated); the caller persists it through the store. The
    /// provider echo of the same event converges by the same law.
    ReactionChanged {
        platform: Platform,
        room_id: RoomId,
        message_id: MessageId,
        emoji: String,
        present: bool,
    },
}

impl From<ProviderEvent> for AppAction {
    fn from(event: ProviderEvent) -> Self {
        Self::Provider(event)
    }
}

/// Instagram session cookies in the wire format the sidecar parses
/// (`name=value; name=value`). The inner string is private and Debug is
/// redacted, so cookies cannot leak through a log or a panic message.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CookieJar(String);

impl CookieJar {
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for CookieJar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CookieJar(<redacted>)")
    }
}

/// A one-shot secret (password or 2FA code). Serialized once into the bounded
/// sidecar command queue, then zeroized on drop. Debug is always redacted, so a
/// stray `{:?}` can never print it. The Go side uses it once and never stores
/// it; only the resulting cookies are persisted (encrypted) by the supervisor.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.0.zeroize();
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// Commands written by core to the Go sidecar's stdin.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum SidecarCommand {
    Start {
        platform: Platform,
        data_dir: String,
        /// Instagram session cookies, pasted by the user. Redacted Debug so a
        /// stray log line can never print them; serialized as a plain string.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cookies: Option<CookieJar>,
        /// T-33: seed WhatsApp's chat list from app-state contacts when the
        /// local message store is (almost) empty.
        #[serde(default)]
        seed_contacts: bool,
    },
    /// Start a native username/password login. The password is used once by
    /// the sidecar and never persisted; successful login emits
    /// `SessionCookies` before `AuthChanged(Connected)`.
    LoginStart {
        platform: Platform,
        flow_id: String,
        username: String,
        password: Secret,
    },
    /// Continue a 2FA challenge (TOTP/SMS/WhatsApp/email/backup code).
    LoginCode {
        platform: Platform,
        flow_id: String,
        code: Secret,
    },
    SendText {
        req_id: String,
        room_id: RoomId,
        text: String,
        reply_to: Option<MessageId>,
    },
    /// T-29: upload and send one file as a document.
    SendFile {
        req_id: String,
        room_id: RoomId,
        path: String,
    },
    /// T-29: outbound typing/composing presence for one room.
    Typing {
        room_id: RoomId,
        typing: bool,
    },
    MarkRead {
        room_id: RoomId,
        message_id: MessageId,
    },
    FetchHistory {
        req_id: String,
        room_id: RoomId,
        before_id: Option<MessageId>,
        limit: u32,
    },
    /// T-32: ask the sidecar to download one attachment into `dest`. The sidecar
    /// writes `dest` atomically when the bytes are complete; the media worker
    /// polls it. Decryption stays inside whatsmeow/messagix, so no key material
    /// crosses the IPC boundary.
    DownloadMedia {
        platform: Platform,
        message_id: MessageId,
        variant: MediaVariant,
        dest: String,
        /// The cache root; the sidecar refuses a `dest` outside it.
        root: String,
        /// Per-kind byte cap; the sidecar aborts past it.
        max_bytes: u64,
        /// WhatsApp downloadable fields (persisted with the media ref).
        direct_path: String,
        media_key: String,
        file_enc_sha256: String,
        file_sha256: String,
        file_length: u64,
        media_type: String,
    },
    /// T-47: lazily query a WhatsApp contact/group preview profile picture.
    FetchAvatar {
        owner: RoomId,
    },
    /// T-33: log the linked WhatsApp device out cleanly, delete the local
    /// session and return to a fresh QR. No other platform accepts it.
    Relink,
    /// Item 9: set or clear one emoji reaction on a WhatsApp message.
    /// `sender` is the target message's author JID (`None` for our own),
    /// which WhatsApp needs to key the reaction. Meta platforms have no
    /// reaction primitive; the UI gates on the capability flag.
    SetReaction {
        room_id: RoomId,
        message_id: MessageId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sender: Option<RoomId>,
        emoji: String,
        present: bool,
    },
    Stop,
}
