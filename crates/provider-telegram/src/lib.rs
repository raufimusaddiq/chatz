#![forbid(unsafe_code)]

//! Native Telegram provider over grammers (pure-Rust MTProto).
//!
//! The provider owns the network/update loop on a Tokio worker and reports
//! owned \`ProviderEvent\`s over a bounded mpsc(256) to the UI thread, which is
//! the only owner of \`AppState\` and SQLite. \`send_text\` is gated by chat-core's
//! \`ConnectedToken\` (L4). Session data and API credentials live in the app data
//! directory, never in the repository.

pub mod media;
pub mod session;

use crate::session::FileSession;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chat_core::{
    AuthInput, AvatarRef, ChatProvider, ConnectedToken, CoreError, MediaError, MediaFetcher,
    MediaRef, MediaVariant, MessageContent, MessageId, MessageStatus, PeerKind, Platform,
    ProviderEvent, Room, RoomId, SyncPhase, UnifiedMessage, sync_complete, sync_done,
    sync_phase_for,
};
use grammers_client::client::{LoginToken, PasswordToken, SignInError, UpdateStream};
use grammers_client::message::{InputMessage, InputReactions, Message};
use grammers_client::peer::{ActionSender, Dialog, Peer, User};
use grammers_client::sender::{SenderPool, UpdatesConfiguration};
use grammers_client::session::types::{PeerId, PeerRef};
use grammers_client::update::Update;
use grammers_client::{Client, InvocationError};
use serde::Deserialize;
use tokio::sync::mpsc;

/// Bounded provider -> UI channel and UI -> provider command channel.
pub const CHANNEL_CAPACITY: usize = 256;

/// Local send sequence: every outgoing command gets a non-empty request id so a
/// failure can be reported before the server assigns a message id.
static SEND_SEQ: AtomicU64 = AtomicU64::new(0);

fn next_req_id() -> MessageId {
    MessageId::new(format!(
        "tg-req-{}",
        SEND_SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Wakes the rune event loop after an event is queued.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// Marker for the Telegram platform capability token.
#[derive(Debug, Clone, Copy)]
pub struct TelegramMark;

/// Everything the UI can ask the Telegram worker to do.
#[derive(Debug)]
pub enum TelegramCommand {
    AuthInput(AuthInput),
    SendText {
        room: RoomId,
        text: String,
        /// T-29: the message being replied to, when any.
        reply_to: Option<MessageId>,
        /// Local request id used to report a failure before the server assigns
        /// a message id. Never empty.
        req_id: MessageId,
    },
    /// T-29: upload and send one file as a document.
    SendFile {
        room: RoomId,
        path: PathBuf,
        reply_to: Option<MessageId>,
        req_id: MessageId,
    },
    /// T-29: outbound typing presence for one room.
    Typing {
        room: RoomId,
        typing: bool,
    },
    /// Item 9: set or clear one emoji reaction on one message.
    SetReaction {
        room: RoomId,
        message_id: MessageId,
        emoji: String,
        present: bool,
    },
    FetchHistory {
        room: RoomId,
        before: Option<MessageId>,
        limit: u32,
    },
    MarkRead {
        room: RoomId,
    },
}

/// Failures inside the provider (distinct from chat-core's \`CoreError\`).
#[derive(Debug, thiserror::Error)]
pub enum TelegramError {
    #[error(
        "this build has no Telegram app credentials: set CHATZ_TG_API_ID/CHATZ_TG_API_HASH when building, or override with TG_API_ID/TG_API_HASH or telegram.json in the app data dir"
    )]
    MissingCredentials,
    #[error("telegram config is invalid: {0}")]
    Config(String),
    #[error("telegram config io: {0}")]
    Io(String),
    #[error("telegram session: {0}")]
    Session(String),
    #[error("telegram rpc: {0}")]
    Rpc(String),
    #[error("telegram command queue is full")]
    QueueFull,
}

/// Loaded credentials + app data location.
#[derive(Clone)]
pub struct TelegramConfig {
    pub api_id: i32,
    pub api_hash: String,
    pub data_dir: PathBuf,
}

#[derive(Debug, Deserialize)]
struct FileConfig {
    api_id: i32,
    api_hash: String,
}

// Never format the api_hash: keep it out of logs and panic messages.
impl std::fmt::Debug for TelegramConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelegramConfig")
            .field("api_id", &self.api_id)
            .field("api_hash", &"<redacted>")
            .field("data_dir", &self.data_dir)
            .finish()
    }
}

/// Compile-time developer credentials, baked by release builds. option_env!
/// reads the build environment only, so nothing lands in a tracked file.
const BAKED_API_ID: Option<&str> = option_env!("CHATZ_TG_API_ID");
const BAKED_API_HASH: Option<&str> = option_env!("CHATZ_TG_API_HASH");

/// True when this binary carries a valid baked pair, i.e. end users only need
/// phone + code. The UI uses it to hide the developer-only credentials hint.
pub fn has_baked_credentials() -> bool {
    baked_pair().is_some_and(|(id, hash)| {
        validate_credentials(id, hash, "CHATZ_TG_API_ID/CHATZ_TG_API_HASH").is_ok()
    })
}

fn baked_pair() -> Option<(&'static str, &'static str)> {
    match (BAKED_API_ID, BAKED_API_HASH) {
        (Some(id), Some(hash)) => Some((id, hash)),
        _ => None,
    }
}

/// Parse and validate one credential source. Never panics; the hash itself
/// never appears in an error, only its source name.
fn validate_credentials(
    id: &str,
    hash: &str,
    source: &str,
) -> Result<(i32, String), TelegramError> {
    let api_id = id
        .trim()
        .parse::<i32>()
        .map_err(|_| TelegramError::Config(format!("{source}: api id is not a number")))?;
    if api_id <= 0 {
        return Err(TelegramError::Config(format!(
            "{source}: api id must be positive"
        )));
    }
    let hash = hash.trim();
    if hash.is_empty() {
        return Err(TelegramError::Config(format!(
            "{source}: api hash is empty"
        )));
    }
    Ok((api_id, hash.to_owned()))
}

/// Pair presence for one credential source. Rust mirror of `CredPair` in
/// `spec/LAWS.bend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredPair {
    Absent,
    Half,
    Present,
}

/// Winning source (or the half/none errors). Rust mirror of `CredResolution`
/// in `spec/LAWS.bend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredResolution {
    None,
    Half,
    Env,
    File,
    Baked,
}

/// One-to-one Rust mirror of `resolve_source` in `spec/LAWS.bend`.
///
/// `debug` is `cfg!(debug_assertions)` at the real call site. Release builds
/// ignore the env and file overrides completely, so only the baked identity can
/// ever be used.
///
/// LAW: cred_env_wins
/// LAW: cred_file_beats_baked
/// LAW: cred_baked_last_resort
/// LAW: cred_env_half_is_error
/// LAW: cred_file_half_is_error
/// LAW: cred_baked_half_is_error
/// LAW: cred_none_missing
/// LAW: release_ignores_overrides
/// LAW: release_unbaked_missing
pub fn resolve_source(
    debug: bool,
    env: CredPair,
    file: CredPair,
    baked: CredPair,
) -> CredResolution {
    if !debug {
        return match baked {
            CredPair::Present => CredResolution::Baked,
            CredPair::Half => CredResolution::Half,
            CredPair::Absent => CredResolution::None,
        };
    }
    match env {
        CredPair::Present => CredResolution::Env,
        CredPair::Half => CredResolution::Half,
        CredPair::Absent => match file {
            CredPair::Present => CredResolution::File,
            CredPair::Half => CredResolution::Half,
            CredPair::Absent => match baked {
                CredPair::Present => CredResolution::Baked,
                CredPair::Half => CredResolution::Half,
                CredPair::Absent => CredResolution::None,
            },
        },
    }
}

#[cfg(debug_assertions)]
fn pair_of(id: bool, hash: bool) -> CredPair {
    match (id, hash) {
        (true, true) => CredPair::Present,
        (false, false) => CredPair::Absent,
        _ => CredPair::Half,
    }
}

/// Presence of the two JSON keys in `telegram.json`. A JSON object with both
/// keys is Present, exactly one key is Half (law `cred_file_half_is_error`), and
/// an unreadable shape stays Present so the parse in the File arm reports the
/// real syntax/strictness error.
fn file_presence(raw: Option<&str>) -> CredPair {
    match raw {
        None => CredPair::Absent,
        Some(raw) => match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(value) => {
                let id = value.get("api_id").is_some();
                let hash = value.get("api_hash").is_some();
                match (id, hash) {
                    (true, true) => CredPair::Present,
                    (false, false) => CredPair::Present,
                    _ => CredPair::Half,
                }
            }
            Err(_) => CredPair::Present,
        },
    }
}

/// Credential order in debug builds: runtime env, then the app-data file, then
/// the values baked into the binary. Env and file are developer overrides only;
/// a release build never reads either, so only the baked identity is used.
///
/// The branch selection is `resolve_source` above, the Rust mirror of
/// `spec/LAWS.bend`.
///
/// Inputs are explicit so the smoke can prove the order with fake values
/// without mutating the process environment.
pub fn resolve_credentials(
    data_dir: &Path,
    env: impl Fn(&str) -> Option<String>,
    baked: Option<(&str, &str)>,
) -> Result<(i32, String), TelegramError> {
    let debug = cfg!(debug_assertions);

    #[cfg(debug_assertions)]
    let (env_pair, env_id, env_hash, file_raw) = {
        let env_value = |key: &str| env(key).filter(|value| !value.trim().is_empty());
        let env_id = env_value("TG_API_ID");
        let env_hash = env_value("TG_API_HASH");
        let env_pair = pair_of(env_id.is_some(), env_hash.is_some());
        // Only consult the file when env cannot win, so an env override still
        // works even when telegram.json is missing or unreadable.
        let file_raw = if env_pair == CredPair::Absent {
            match std::fs::read_to_string(data_dir.join("telegram.json")) {
                Ok(raw) => Some(raw),
                // No override file: fall through to the build-time pair.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(TelegramError::Io(error.to_string())),
            }
        } else {
            None
        };
        (env_pair, env_id, env_hash, file_raw)
    };
    // Release builds ignore the developer env and file overrides entirely.
    #[cfg(not(debug_assertions))]
    let (env_pair, env_id, env_hash, file_raw): (
        CredPair,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = {
        let _ = (data_dir, &env);
        (CredPair::Absent, None, None, None)
    };

    // A file with both keys is Present, exactly one key is Half
    // (`cred_file_half_is_error`), and a malformed file stays Present so the
    // parse in the File arm reports the real error.
    let file_pair = file_presence(file_raw.as_deref());
    let baked_pair = if baked.is_some() {
        CredPair::Present
    } else {
        CredPair::Absent
    };

    match resolve_source(debug, env_pair, file_pair, baked_pair) {
        CredResolution::Env => match (env_id, env_hash) {
            (Some(id), Some(hash)) => validate_credentials(&id, &hash, "TG_API_ID/TG_API_HASH"),
            // The Half arm below owns this case; keep a clear error if the
            // mirror ever changes.
            _ => Err(TelegramError::Config(String::from(
                "set both TG_API_ID and TG_API_HASH, or neither",
            ))),
        },
        CredResolution::File => {
            let raw = file_raw.ok_or_else(|| {
                TelegramError::Config(String::from("telegram.json: file disappeared"))
            })?;
            let file: FileConfig = serde_json::from_str(&raw)
                .map_err(|error| TelegramError::Config(format!("telegram.json: {error}")))?;
            validate_credentials(&file.api_id.to_string(), &file.api_hash, "telegram.json")
        }
        CredResolution::Baked => match baked {
            Some((id, hash)) => validate_credentials(id, hash, "CHATZ_TG_API_ID/CHATZ_TG_API_HASH"),
            None => Err(TelegramError::MissingCredentials),
        },
        CredResolution::Half => Err(TelegramError::Config(String::from(
            "an incomplete credential source: set both values (TG_API_ID/TG_API_HASH, telegram.json api_id/api_hash, or the baked pair)",
        ))),
        CredResolution::None => Err(TelegramError::MissingCredentials),
    }
}

impl TelegramConfig {
    /// Resolve credentials and locate the app data dir. Release builds use the
    /// baked pair only; env and `telegram.json` are debug overrides.
    pub fn load() -> Result<Self, TelegramError> {
        let data_dir = app_data_dir();
        #[cfg(debug_assertions)]
        let (api_id, api_hash) =
            resolve_credentials(&data_dir, |key| std::env::var(key).ok(), baked_pair())?;
        #[cfg(not(debug_assertions))]
        let (api_id, api_hash) = resolve_credentials(&data_dir, |_| None, baked_pair())?;
        Ok(Self {
            api_id,
            api_hash,
            data_dir,
        })
    }

    /// Session file beside the config. Covered by .gitignore patterns.
    pub fn session_path(&self) -> PathBuf {
        self.data_dir.join("telegram.session")
    }
}

/// OS config dir: %APPDATA% on Windows, XDG_CONFIG_HOME or ~/.config elsewhere.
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

/// Shared slot populated with the live [`media::TelegramFetcher`] once the
/// client is constructed inside [`run_with_fetcher`].
#[derive(Clone, Default)]
pub struct TelegramFetcherHandle {
    inner: Arc<std::sync::Mutex<Option<media::TelegramFetcher>>>,
}

impl std::fmt::Debug for TelegramFetcherHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelegramFetcherHandle").finish()
    }
}

impl TelegramFetcherHandle {
    pub fn new() -> Self {
        Self::default()
    }

    fn set(&self, fetcher: media::TelegramFetcher) {
        if let Ok(mut guard) = self.inner.lock() {
            *guard = Some(fetcher);
        }
    }
}

impl MediaFetcher for TelegramFetcherHandle {
    fn fetch(
        &self,
        media: &MediaRef,
        variant: MediaVariant,
        destination: &Path,
        progress: &mut dyn FnMut(u64, u64),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<u64, MediaError> {
        let fetcher = self
            .inner
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .ok_or_else(|| MediaError::Failed(String::from("Telegram client is not ready yet")))?;
        fetcher.fetch(media, variant, destination, progress, cancelled)
    }
}

/// UI-side handle. Cheap to clone; all calls enqueue on the bounded channel.
#[derive(Debug, Clone)]
pub struct TelegramProvider {
    commands: mpsc::Sender<TelegramCommand>,
    fetcher: TelegramFetcherHandle,
}

impl TelegramProvider {
    pub fn new(commands: mpsc::Sender<TelegramCommand>) -> Self {
        Self {
            commands,
            fetcher: TelegramFetcherHandle::new(),
        }
    }

    pub fn with_fetcher(
        commands: mpsc::Sender<TelegramCommand>,
        fetcher: TelegramFetcherHandle,
    ) -> Self {
        Self { commands, fetcher }
    }

    pub fn fetcher(&self) -> Arc<dyn MediaFetcher> {
        Arc::new(self.fetcher.clone())
    }

    pub fn send_auth_input(&self, input: AuthInput) -> Result<(), TelegramError> {
        self.commands
            .try_send(TelegramCommand::AuthInput(input))
            .map_err(|_| TelegramError::QueueFull)
    }

    pub fn fetch_history(
        &self,
        room: RoomId,
        before: Option<MessageId>,
        limit: u32,
    ) -> Result<(), TelegramError> {
        self.commands
            .try_send(TelegramCommand::FetchHistory {
                room,
                before,
                limit,
            })
            .map_err(|_| TelegramError::QueueFull)
    }

    pub fn mark_read(&self, room: RoomId) -> Result<(), TelegramError> {
        self.commands
            .try_send(TelegramCommand::MarkRead { room })
            .map_err(|_| TelegramError::QueueFull)
    }
}

/// L4: sending is impossible without a \`ConnectedToken\` issued by chat-core.
impl ChatProvider for TelegramProvider {
    type Platform = TelegramMark;

    const SUPPORTS_FILES: bool = true;

    fn send_text(
        &self,
        token: &ConnectedToken<'_, Self::Platform>,
        room: &RoomId,
        text: &str,
        reply_to: Option<&MessageId>,
    ) -> Result<MessageId, CoreError> {
        if token.platform() != Platform::Telegram {
            return Err(CoreError::NotConnected(token.platform()));
        }
        let req_id = next_req_id();
        self.commands
            .try_send(TelegramCommand::SendText {
                room: room.clone(),
                text: text.to_owned(),
                reply_to: reply_to.cloned(),
                req_id: req_id.clone(),
            })
            .map_err(|_| CoreError::Provider(String::from("telegram command queue is full")))?;
        Ok(req_id)
    }

    fn send_file(
        &self,
        token: &ConnectedToken<'_, Self::Platform>,
        room: &RoomId,
        path: &Path,
    ) -> Result<MessageId, CoreError> {
        if token.platform() != Platform::Telegram {
            return Err(CoreError::NotConnected(token.platform()));
        }
        let req_id = next_req_id();
        self.commands
            .try_send(TelegramCommand::SendFile {
                room: room.clone(),
                path: path.to_path_buf(),
                reply_to: None,
                req_id: req_id.clone(),
            })
            .map_err(|_| CoreError::Provider(String::from("telegram command queue is full")))?;
        Ok(req_id)
    }

    fn send_typing(
        &self,
        token: &ConnectedToken<'_, Self::Platform>,
        room: &RoomId,
        typing: bool,
    ) -> Result<(), CoreError> {
        if token.platform() != Platform::Telegram {
            return Err(CoreError::NotConnected(token.platform()));
        }
        self.commands
            .try_send(TelegramCommand::Typing {
                room: room.clone(),
                typing,
            })
            .map_err(|_| CoreError::Provider(String::from("telegram command queue is full")))
    }

    /// Item 9: Telegram reactions are first-class (`messages.SendReaction`).
    const SUPPORTS_REACTIONS: bool = true;

    fn set_reaction(
        &self,
        token: &ConnectedToken<'_, Self::Platform>,
        room: &RoomId,
        message_id: &MessageId,
        _sender: Option<&RoomId>,
        emoji: &str,
        present: bool,
    ) -> Result<(), CoreError> {
        if token.platform() != Platform::Telegram {
            return Err(CoreError::NotConnected(token.platform()));
        }
        self.commands
            .try_send(TelegramCommand::SetReaction {
                room: room.clone(),
                message_id: message_id.clone(),
                emoji: emoji.to_owned(),
                present,
            })
            .map_err(|_| CoreError::Provider(String::from("telegram command queue is full")))
    }
}

/// One dialog's list metadata. The grammers `Dialog` (a network type) is
/// converted to this snapshot, so the mapping to events is pure and can run
/// against a fake dialog source offline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogSnapshot {
    pub room_id: String,
    pub title: String,
    pub peer_kind: PeerKind,
    pub unread: u32,
    pub pinned: bool,
    pub archived: bool,
    /// T-34: Unix-ms end of the dialog mute, or `None`. The core compares it
    /// with the current time; an expired mute counts unread again.
    pub mute_until: Option<i64>,
    pub preview: Option<String>,
    pub last_timestamp: Option<i64>,
}

/// Join a person's first and last name. Empty parts are dropped; no part is
/// ever a raw id.
pub fn display_name(first: Option<&str>, last: Option<&str>) -> Option<String> {
    let first = first.map(str::trim).filter(|value| !value.is_empty());
    let last = last.map(str::trim).filter(|value| !value.is_empty());
    match (first, last) {
        (Some(first), Some(last)) => Some(format!("{first} {last}")),
        (Some(first), None) => Some(first.to_owned()),
        (None, Some(last)) => Some(last.to_owned()),
        (None, None) => None,
    }
}

fn peer_sender_name(peer: &Peer) -> Option<String> {
    match peer {
        Peer::User(user) => display_name(user.first_name(), user.last_name()),
        Peer::Group(group) => group.title().map(str::to_owned),
        Peer::Channel(channel) => Some(channel.title().to_owned()),
        Peer::Community(community) => Some(community.title().to_owned()),
    }
}

fn peer_title(peer: &Peer) -> String {
    peer_sender_name(peer).unwrap_or_else(|| match peer {
        Peer::User(_) => String::from("Telegram user"),
        Peer::Group(_) | Peer::Community(_) => String::from("Telegram group"),
        Peer::Channel(_) => String::from("Telegram channel"),
    })
}

fn peer_kind(peer: &Peer) -> PeerKind {
    match peer {
        Peer::User(_) => PeerKind::User,
        Peer::Group(_) | Peer::Community(_) => PeerKind::Group,
        Peer::Channel(_) => PeerKind::Channel,
    }
}

/// Telegram's mute end is Unix seconds; the core stores Unix milliseconds.
/// `None` and 0 mean unmuted; i32::MAX stays a far-future mute.
fn mute_until_ms(settings: &grammers_client::tl::enums::PeerNotifySettings) -> Option<i64> {
    let grammers_client::tl::enums::PeerNotifySettings::Settings(inner) = settings;
    inner
        .mute_until
        .filter(|until| *until > 0)
        .map(|until| i64::from(until).saturating_mul(1000))
}

/// Last-message preview. Group/channel previews are prefixed with the
/// sender's name (never a raw id) so a list row reads "Ada: hello".
fn preview_of(message: &Message, kind: PeerKind) -> String {
    let body = if message.text().is_empty() {
        String::from("attachment")
    } else {
        message.text().to_owned()
    };
    if matches!(kind, PeerKind::Group | PeerKind::Channel)
        && !message.outgoing()
        && let Some(name) = message.sender().and_then(peer_sender_name)
    {
        return format!("{name}: {body}");
    }
    body
}

/// The archived flag of one dialog. A dialog fetched from the raw folder-1
/// pass is archived even when Telegram omits `folder_id`; a main-folder
/// dialog is archived only when its raw `folder_id` is 1 (Telegram's archive).
///
/// LAW: archive_pass_always_archives
/// LAW: main_folder_archived_by_folder_id
/// LAW: main_folder_plain_not_archived
pub fn dialog_archived(from_archive_pass: bool, raw_folder_id: Option<i32>) -> bool {
    from_archive_pass || raw_folder_id == Some(1)
}

/// Convert a grammers dialog to the pure snapshot. Folder/community pseudo
/// entries have no room; they are skipped. `from_archive_pass` marks the raw
/// folder-1 pass, which archives every dialog it returns.
fn dialog_snapshot(dialog: &Dialog, from_archive_pass: bool) -> Option<DialogSnapshot> {
    let (unread, pinned, folder_id, notify_settings) = match &dialog.raw {
        grammers_client::tl::enums::Dialog::Dialog(raw) => (
            raw.unread_count,
            raw.pinned,
            raw.folder_id,
            Some(&raw.notify_settings),
        ),
        _ => return None,
    };
    let kind = peer_kind(&dialog.peer);
    let mute_until = notify_settings.and_then(mute_until_ms);
    let preview = dialog
        .last_message
        .as_ref()
        .map(|message| preview_of(message, kind));
    let last_timestamp = dialog
        .last_message
        .as_ref()
        .map(|message| message.date().as_millisecond());
    Some(DialogSnapshot {
        room_id: dialog.peer.id().to_string(),
        title: peer_title(&dialog.peer),
        peer_kind: kind,
        unread: u32::try_from(unread.max(0)).unwrap_or(u32::MAX),
        pinned,
        // Telegram's archive is folder 1; the raw folder-1 pass forces it.
        archived: dialog_archived(from_archive_pass, folder_id),
        mute_until,
        preview,
        last_timestamp,
    })
}

/// The two events one dialog produces: the room row (title) and its list
/// metadata (server unread, flags, kind, preview). Pure, so the offline smoke
/// can drive it with a fake dialog source.
pub fn dialog_events(snapshot: DialogSnapshot) -> [ProviderEvent; 2] {
    let room_id = RoomId::new(snapshot.room_id.clone());
    [
        ProviderEvent::RoomUpserted {
            room: Room {
                id: room_id.clone(),
                platform: Platform::Telegram,
                name: snapshot.title,
            },
        },
        ProviderEvent::DialogUpserted {
            platform: Platform::Telegram,
            room_id,
            unread: snapshot.unread,
            pinned: snapshot.pinned,
            archived: snapshot.archived,
            mute_until: snapshot.mute_until,
            peer_kind: snapshot.peer_kind,
            last_preview: snapshot.preview,
            last_timestamp: snapshot.last_timestamp,
        },
    ]
}

/// Phase for a progress tick. The provider emits `Connecting` before the first
/// page and `Error` on a non-retryable failure; every page in between is a
/// `Syncing`/`UpToDate` computed here.
pub fn sync_progress_phase(done: u32, total: Option<u32>) -> SyncPhase {
    sync_phase_for(sync_complete(done, total))
}

/// Telegram's flood-wait for this error, if it is one. grammers auto-sleeps
/// waits under its configured threshold and forwards longer ones.
pub fn flood_wait_seconds(error: &InvocationError) -> Option<u32> {
    match error {
        InvocationError::Rpc(rpc) if rpc.name == "FLOOD_WAIT" => rpc.value,
        _ => None,
    }
}

/// In-flight login state kept by the worker (never shared).
struct AuthSession {
    login: Option<LoginToken>,
    password: Option<PasswordToken>,
    pending_connect: bool,
}

/// Drive the provider until the UI drops its handle.
pub async fn run(
    config: TelegramConfig,
    events: mpsc::Sender<ProviderEvent>,
    commands: mpsc::Receiver<TelegramCommand>,
    wake: Wake,
) -> Result<(), TelegramError> {
    run_with_fetcher(config, events, commands, wake, None).await
}

/// Drive the provider and publish the live [`media::TelegramFetcher`] into
/// `fetcher_handle` so `MediaService` can download avatars and attachments.
pub async fn run_with_fetcher(
    config: TelegramConfig,
    events: mpsc::Sender<ProviderEvent>,
    mut commands: mpsc::Receiver<TelegramCommand>,
    wake: Wake,
    fetcher_handle: Option<TelegramFetcherHandle>,
) -> Result<(), TelegramError> {
    if let Some(parent) = config.session_path().parent() {
        std::fs::create_dir_all(parent).map_err(|error| TelegramError::Io(error.to_string()))?;
    }

    let session = FileSession::open(config.session_path())
        .map_err(|error| TelegramError::Session(error.to_string()))?;
    let SenderPool {
        runner,
        updates,
        handle,
    } = SenderPool::new(Arc::new(session), config.api_id);
    let client = Client::new(handle);
    if let Some(slot) = fetcher_handle.as_ref() {
        slot.set(media::TelegramFetcher::new(
            client.clone(),
            tokio::runtime::Handle::current(),
        ));
    }
    let pool_task = tokio::spawn(runner.run());

    let mut updates = Some(updates);
    let mut stream: Option<UpdateStream> = None;
    let mut peers: BTreeMap<RoomId, PeerRef> = BTreeMap::new();
    let mut seen_avatars = AvatarSeen::default();
    let mut reaction_seen = ReactionSeen::default();
    let mut auth = AuthSession {
        login: None,
        password: None,
        pending_connect: false,
    };

    let authorized = client.is_authorized().await;
    match authorized {
        Ok(true) => {
            if emit(
                &events,
                &wake,
                ProviderEvent::AuthChanged {
                    platform: Platform::Telegram,
                    state: chat_core::AuthState::Connected,
                    detail: None,
                    flow_id: None,
                },
            )
            .await
            {
                ensure_stream(&client, &mut updates, &mut stream).await;
                load_dialogs(&client, &events, &wake, &mut peers, &mut seen_avatars).await;
                load_archived_dialogs(&client, &events, &wake, &mut peers, &mut seen_avatars)
                    .await;
            }
        }
        Ok(false) => {
            let _ = emit(
                &events,
                &wake,
                ProviderEvent::AuthChanged {
                    platform: Platform::Telegram,
                    state: chat_core::AuthState::WaitingForPhone,
                    detail: None,
                    flow_id: None,
                },
            )
            .await;
        }
        Err(error) => {
            let _ = emit(
                &events,
                &wake,
                ProviderEvent::AuthChanged {
                    platform: Platform::Telegram,
                    state: chat_core::AuthState::Error,
                    detail: Some(format!("authorization check failed: {error}")),
                    flow_id: None,
                },
            )
            .await;
        }
    }

    loop {
        let update_future = async {
            match stream.as_mut() {
                Some(update_stream) => update_stream.next().await,
                None => std::future::pending::<Result<Update, InvocationError>>().await,
            }
        };

        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else {
                    break;
                };
                match command {
                    TelegramCommand::AuthInput(input) => {
                        handle_auth(&client, &config, input, &events, &wake, &mut auth).await;
                    }
                    TelegramCommand::SendText {
                        room,
                        text,
                        reply_to,
                        req_id,
                    } => {
                        send_text(
                            &client,
                            &events,
                            &wake,
                            &peers,
                            &room,
                            &text,
                            reply_to.as_ref(),
                            req_id,
                        )
                        .await;
                    }
                    TelegramCommand::SendFile {
                        room,
                        path,
                        reply_to,
                        req_id,
                    } => {
                        send_file(
                            &client,
                            &events,
                            &wake,
                            &peers,
                            &room,
                            &path,
                            reply_to.as_ref(),
                            req_id,
                        )
                        .await;
                    }
                    TelegramCommand::Typing { room, typing } => {
                        send_typing(&client, &peers, &room, typing).await;
                    }
                    TelegramCommand::SetReaction {
                        room,
                        message_id,
                        emoji,
                        present,
                    } => {
                        set_reaction(&client, &peers, &room, &message_id, &emoji, present).await;
                    }
                    TelegramCommand::FetchHistory { room, before, limit } => {
                        fetch_history(
                            &client,
                            &events,
                            &wake,
                            &peers,
                            &mut seen_avatars,
                            &room,
                            before,
                            limit,
                        )
                        .await;
                    }
                    TelegramCommand::MarkRead { room } => {
                        if let Some(peer) = peers.get(&room).copied() {
                            let _ = client.mark_as_read(peer).await;
                        }
                    }
                }
            }
            result = update_future => {
                if let Ok(update) = result {
                    handle_update(update, &events, &wake, &mut peers, &mut seen_avatars, &mut reaction_seen).await;
                }
            }
        }

        if auth.pending_connect {
            auth.pending_connect = false;
            ensure_stream(&client, &mut updates, &mut stream).await;
            load_dialogs(&client, &events, &wake, &mut peers, &mut seen_avatars).await;
            load_archived_dialogs(&client, &events, &wake, &mut peers, &mut seen_avatars).await;
        }
    }

    if let Some(update_stream) = stream.as_ref() {
        let _ = update_stream.sync_update_state().await;
    }
    client.disconnect();
    let _ = pool_task.await;
    Ok(())
}

async fn emit(events: &mpsc::Sender<ProviderEvent>, wake: &Wake, event: ProviderEvent) -> bool {
    if events.send(event).await.is_err() {
        return false;
    }
    wake();
    true
}

async fn ensure_stream(
    client: &Client,
    updates: &mut Option<
        tokio::sync::mpsc::Receiver<grammers_client::session::updates::UpdatesLike>,
    >,
    stream: &mut Option<UpdateStream>,
) {
    if stream.is_some() {
        return;
    }
    let Some(receiver) = updates.take() else {
        return;
    };
    if let Ok(created) = client
        .stream_updates(receiver, UpdatesConfiguration { catch_up: true })
        .await
    {
        *stream = Some(created);
    }
}

/// At most this many flood-wait sleeps before the pager gives up with `Error`.
const MAX_FLOOD_RETRIES: u32 = 5;

async fn emit_sync(
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    phase: SyncPhase,
    done: u32,
    total: Option<u32>,
) -> bool {
    emit(
        events,
        wake,
        ProviderEvent::SyncProgress {
            platform: Platform::Telegram,
            phase,
            done: sync_done(done, total),
            total,
        },
    )
    .await
}

/// Page through every dialog (no small cap) and emit one room row plus its list
/// metadata for each. Progress is reported per page. A long flood-wait sleeps
/// the worker, not the UI thread/channel, and is retried a bounded number of
/// times.
///
/// ponytail: grammers 0.12 `iter_dialogs` pages the main folder only; folder 1
/// (Archive) is paged separately by `load_archived_dialogs` with a raw
/// `GetDialogs` request. The `SyncProgress` shape has no detail field, so a
/// flood-wait is surfaced as `Syncing` (the UI's generic label) rather than
/// "Syncing (rate limited)".
const AVATAR_SEEN_CAP: usize = 4096;

/// Bounded per-session dedup so repeated messages from the same sender/room do
/// not flood the bounded event channel with identical `AvatarUpserted` events.
#[derive(Default)]
struct AvatarSeen {
    versions: BTreeMap<RoomId, Option<String>>,
}

impl AvatarSeen {
    fn record(&mut self, owner: &RoomId, version: Option<&str>) -> bool {
        let next = version.map(str::to_owned);
        if self.versions.get(owner) == Some(&next) {
            return false;
        }
        self.versions.insert(owner.clone(), next);
        while self.versions.len() > AVATAR_SEEN_CAP {
            let Some(oldest) = self.versions.keys().next().cloned() else {
                break;
            };
            self.versions.remove(&oldest);
        }
        true
    }
}

async fn emit_peer_avatar(
    peer: &Peer,
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    seen: &mut AvatarSeen,
) -> bool {
    let owner = RoomId::new(peer.id().to_string());
    let extracted = media::peer_avatar(peer);
    if let Some((_, photo_id, ref stripped)) = extracted
        && let Ok(Some(reference)) = peer.to_ref().await
    {
        media::remember_avatar(&owner, reference, photo_id, stripped.clone());
    }
    let avatar: Option<AvatarRef> = extracted.map(|(avatar, _, _)| avatar);
    let version = avatar.as_ref().map(|item| item.version.as_str());
    if !seen.record(&owner, version) {
        return true;
    }
    emit(
        events,
        wake,
        ProviderEvent::AvatarUpserted {
            platform: Platform::Telegram,
            owner,
            avatar,
        },
    )
    .await
}

async fn load_dialogs(
    client: &Client,
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    peers: &mut BTreeMap<RoomId, PeerRef>,
    seen_avatars: &mut AvatarSeen,
) {
    let _ = emit_sync(events, wake, SyncPhase::Connecting, 0, None).await;
    let mut dialogs = client.iter_dialogs();
    let total = dialogs
        .total()
        .await
        .ok()
        .and_then(|count| u32::try_from(count).ok());
    let mut done = 0_u32;
    let mut floods = 0_u32;
    loop {
        match dialogs.next().await {
            Ok(Some(dialog)) => {
                floods = 0;
                done = done.saturating_add(1);
                if let Some(snapshot) = dialog_snapshot(&dialog, false) {
                    if let Ok(Some(reference)) = dialog.peer.to_ref().await {
                        peers.insert(RoomId::new(snapshot.room_id.clone()), reference);
                    }
                    for event in dialog_events(snapshot) {
                        if !emit(events, wake, event).await {
                            return;
                        }
                    }
                    if !emit_peer_avatar(&dialog.peer, events, wake, seen_avatars).await {
                        return;
                    }
                    if let Some(sender) = dialog
                        .last_message
                        .as_ref()
                        .and_then(|message| message.sender())
                        && sender.id() != dialog.peer.id()
                        && !emit_peer_avatar(sender, events, wake, seen_avatars).await
                    {
                        return;
                    }
                }
                let phase = sync_progress_phase(done, total);
                let _ = emit_sync(events, wake, phase, done, total).await;
            }
            Ok(None) => break,
            Err(error) => {
                if let Some(seconds) = flood_wait_seconds(&error) {
                    floods = floods.saturating_add(1);
                    if floods > MAX_FLOOD_RETRIES {
                        let _ = emit_sync(events, wake, SyncPhase::Error, done, total).await;
                        return;
                    }
                    // Keep Syncing; sleep cooperatively, then retry the page.
                    let _ = emit_sync(events, wake, SyncPhase::Syncing, done, total).await;
                    tokio::time::sleep(Duration::from_secs(u64::from(seconds.max(1)))).await;
                    continue;
                }
                let _ = emit_sync(events, wake, SyncPhase::Error, done, total).await;
                return;
            }
        }
    }
    let _ = emit_sync(events, wake, SyncPhase::UpToDate, done, total).await;
}

/// At most this many dialogs per raw `messages.getDialogs` request, matching
/// grammers' `DialogIter` page size.
const ARCHIVE_PAGE_LIMIT: i32 = 100;

/// Whether the archive pager requests another page. It continues only on a
/// full page that carries a cursor anchor; a short page, a final `Dialogs`, a
/// `DialogsNotModified` or a missing anchor ends the pass (no infinite loop).
///
/// LAW: archive_pager_short_page_ends
/// LAW: archive_pager_full_page_needs_anchor
/// LAW: archive_pager_full_page_with_anchor_continues
pub fn archive_pager_continues(page_full: bool, has_anchor: bool) -> bool {
    page_full && has_anchor
}

/// One raw `messages.getDialogs` page: the dialogs plus the messages, users
/// and chats that resolve them.
#[derive(Debug)]
struct ArchivePage {
    dialogs: Vec<grammers_client::tl::enums::Dialog>,
    messages: Vec<grammers_client::tl::enums::Message>,
    users: Vec<grammers_client::tl::enums::User>,
    chats: Vec<grammers_client::tl::enums::Chat>,
}

/// The cursor for the next archive page: Telegram continues from the page's
/// oldest message (date, id, peer). `None` when the page carries no message
/// or no raw user/chat matches the peer, which ends the pass.
fn archive_page_anchor(page: &ArchivePage) -> Option<(i32, i32, grammers_client::tl::enums::InputPeer)> {
    let message = page.messages.last()?;
    let grammers_client::tl::enums::Message::Message(inner) = message else {
        return None;
    };
    let peer_ref = match &inner.peer_id {
        grammers_client::tl::enums::Peer::User(peer) => PeerRef::from(
            page.users
                .iter()
                .find(|user| user.id() == peer.user_id)?,
        ),
        grammers_client::tl::enums::Peer::Chat(peer) => PeerRef::from(
            page.chats
                .iter()
                .find(|chat| chat.id() == peer.chat_id)?,
        ),
        grammers_client::tl::enums::Peer::Channel(peer) => PeerRef::from(
            page.chats
                .iter()
                .find(|chat| chat.id() == peer.channel_id)?,
        ),
    };
    Some((
        inner.date,
        inner.id,
        grammers_client::tl::enums::InputPeer::from(&peer_ref),
    ))
}

/// Map one raw archive page into the same events the main pass emits: a room
/// row plus list metadata per dialog, with `archived = true`. Folder/community
/// pseudo entries have no room and are skipped. Returns false when the event
/// channel is closed.
///
/// ponytail: grammers 0.12 keeps `PeerMap` and `Dialog::new` crate-private, so
/// the raw pass builds `Dialog` values with `last_message: None` — archived
/// rows sync flags, unread and avatars but no snapshot watermark or preview.
/// Upgrade when grammers exposes a peer map or a public `Dialog::new`.
async fn emit_archive_page(
    client: &Client,
    page: &ArchivePage,
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    peers: &mut BTreeMap<RoomId, PeerRef>,
    seen_avatars: &mut AvatarSeen,
) -> bool {
    let mut resolved: HashMap<PeerId, Peer> = HashMap::new();
    for user in &page.users {
        let peer = Peer::User(User::from_raw(client, user.clone()));
        resolved.insert(peer.id(), peer);
    }
    for chat in &page.chats {
        let peer = Peer::from_raw(client, chat.clone());
        resolved.insert(peer.id(), peer);
    }
    for raw_dialog in &page.dialogs {
        let grammers_client::tl::enums::Dialog::Dialog(raw) = raw_dialog else {
            continue;
        };
        let Some(peer) = resolved.get(&PeerId::from(&raw.peer)) else {
            continue;
        };
        let dialog = Dialog {
            raw: raw_dialog.clone(),
            peer: peer.clone(),
            last_message: None,
        };
        let Some(snapshot) = dialog_snapshot(&dialog, true) else {
            continue;
        };
        if let Ok(Some(reference)) = peer.to_ref().await {
            peers.insert(RoomId::new(snapshot.room_id.clone()), reference);
        }
        for event in dialog_events(snapshot) {
            if !emit(events, wake, event).await {
                return false;
            }
        }
        if !emit_peer_avatar(peer, events, wake, seen_avatars).await {
            return false;
        }
    }
    true
}

/// Telegram's archive is folder 1, which `client.iter_dialogs` never returns:
/// this raw `messages.getDialogs` pass pages it and emits every dialog with
/// `archived = true` through the same snapshot -> events mapping as the main
/// folder. Paging mirrors grammers' `DialogIter`: a full `DialogsSlice`
/// advances the cursor from the page's oldest message; a short page, a final
/// `Dialogs` or a `DialogsNotModified` ends the pass. A long flood-wait sleeps
/// the worker and is retried a bounded number of times, then the pass ends
/// silently (the main folder's progress already reported the sync).
async fn load_archived_dialogs(
    client: &Client,
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    peers: &mut BTreeMap<RoomId, PeerRef>,
    seen_avatars: &mut AvatarSeen,
) {
    let limit = usize::try_from(ARCHIVE_PAGE_LIMIT).unwrap_or(usize::MAX);
    let mut offset_date = 0_i32;
    let mut offset_id = 0_i32;
    let mut offset_peer = grammers_client::tl::enums::InputPeer::Empty;
    let mut exclude_pinned = false;
    let mut floods = 0_u32;
    loop {
        let request = grammers_client::tl::functions::messages::GetDialogs {
            exclude_pinned,
            folder_id: Some(1),
            offset_date,
            offset_id,
            offset_peer: offset_peer.clone(),
            limit: ARCHIVE_PAGE_LIMIT,
            hash: 0,
        };
        match client.invoke(&request).await {
            Ok(dialogs) => {
                floods = 0;
                let (page, page_full) = match dialogs {
                    grammers_client::tl::enums::messages::Dialogs::Dialogs(page) => (
                        ArchivePage {
                            dialogs: page.dialogs,
                            messages: page.messages,
                            users: page.users,
                            chats: page.chats,
                        },
                        false,
                    ),
                    grammers_client::tl::enums::messages::Dialogs::Slice(page) => {
                        let page_full = page.dialogs.len() >= limit;
                        (
                            ArchivePage {
                                dialogs: page.dialogs,
                                messages: page.messages,
                                users: page.users,
                                chats: page.chats,
                            },
                            page_full,
                        )
                    }
                    grammers_client::tl::enums::messages::Dialogs::NotModified(_) => break,
                };
                if !emit_archive_page(client, &page, events, wake, peers, seen_avatars).await {
                    return;
                }
                let anchor = archive_page_anchor(&page);
                if !archive_pager_continues(page_full, anchor.is_some()) {
                    break;
                }
                let Some((date, id, peer)) = anchor else {
                    break;
                };
                offset_date = date;
                offset_id = id;
                offset_peer = peer;
                exclude_pinned = true;
            }
            Err(error) => {
                floods = floods.saturating_add(1);
                if floods > MAX_FLOOD_RETRIES {
                    return;
                }
                let Some(seconds) = flood_wait_seconds(&error) else {
                    return;
                };
                tokio::time::sleep(Duration::from_secs(u64::from(seconds.max(1)))).await;
            }
        }
    }
}

async fn push_room(
    peer: &Peer,
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    peers: &mut BTreeMap<RoomId, PeerRef>,
    seen_avatars: &mut AvatarSeen,
) {
    let room_id = RoomId::new(peer.id().to_string());
    // Never fall back to the raw peer id as a display name.
    let name = peer_title(peer);
    if let Ok(Some(reference)) = peer.to_ref().await {
        peers.insert(room_id.clone(), reference);
    }
    let _ = emit(
        events,
        wake,
        ProviderEvent::RoomUpserted {
            room: Room {
                id: room_id,
                platform: Platform::Telegram,
                name,
            },
        },
    )
    .await;
    let _ = emit_peer_avatar(peer, events, wake, seen_avatars).await;
}

async fn handle_update(
    update: Update,
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    peers: &mut BTreeMap<RoomId, PeerRef>,
    seen_avatars: &mut AvatarSeen,
    reaction_seen: &mut ReactionSeen,
) {
    match update {
        Update::NewMessage(message) | Update::MessageEdited(message) => {
            if let Some(peer) = message.peer() {
                push_room(peer, events, wake, peers, seen_avatars).await;
            }
            if let Some(sender) = message.sender() {
                let _ = emit_peer_avatar(sender, events, wake, seen_avatars).await;
            }
            if let Some(event) = message_event(&message) {
                let _ = emit(events, wake, event).await;
            }
        }
        Update::Raw(raw) => match raw.raw {
            grammers_client::tl::enums::Update::UserTyping(typing) => {
                let peer = PeerId::from(grammers_client::tl::enums::Peer::User(
                    grammers_client::tl::types::PeerUser {
                        user_id: typing.user_id,
                    },
                ));
                let _ = emit(events, wake, typing_event(peer, typing.action)).await;
            }
            grammers_client::tl::enums::Update::ChatUserTyping(typing) => {
                let peer = PeerId::from(grammers_client::tl::enums::Peer::Chat(
                    grammers_client::tl::types::PeerChat {
                        chat_id: typing.chat_id,
                    },
                ));
                let _ = emit(events, wake, typing_event(peer, typing.action)).await;
            }
            grammers_client::tl::enums::Update::ChannelUserTyping(typing) => {
                let peer = PeerId::from(grammers_client::tl::enums::Peer::Channel(
                    grammers_client::tl::types::PeerChannel {
                        channel_id: typing.channel_id,
                    },
                ));
                let _ = emit(events, wake, typing_event(peer, typing.action)).await;
            }
            // Receipt that the remote side read our messages up to max_id.
            grammers_client::tl::enums::Update::ReadHistoryOutbox(read) => {
                let peer = PeerId::from(read.peer);
                let _ = emit(
                    events,
                    wake,
                    ProviderEvent::MessageStatusUpdated {
                        platform: Platform::Telegram,
                        room_id: RoomId::new(peer.to_string()),
                        message_id: MessageId::new(read.max_id.to_string()),
                        status: MessageStatus::Read,
                    },
                )
                .await;
            }
            // T-34: a live mute change. Only one peer's mute end changes.
            grammers_client::tl::enums::Update::NotifySettings(update) => {
                if let grammers_client::tl::enums::NotifyPeer::Peer(notify) = update.peer {
                    let peer = PeerId::from(notify.peer);
                    let _ = emit(
                        events,
                        wake,
                        ProviderEvent::DialogMuted {
                            platform: Platform::Telegram,
                            room_id: RoomId::new(peer.to_string()),
                            mute_until: mute_until_ms(&update.notify_settings),
                        },
                    )
                    .await;
                }
            }
            // Item 9: the full aggregated reaction set of one message changed;
            // diff it against the remembered set into per-emoji events, the
            // same shape every provider emits.
            grammers_client::tl::enums::Update::MessageReactions(update) => {
                let peer = PeerId::from(update.peer);
                let room_id = RoomId::new(peer.to_string());
                let id = MessageId::new(update.msg_id.to_string());
                let emojis = reaction_emojis(Some(&update.reactions));
                for (emoji, present) in reaction_seen.diff(&id, &emojis) {
                    let _ = emit(
                        events,
                        wake,
                        ProviderEvent::ReactionChanged {
                            platform: Platform::Telegram,
                            room_id: room_id.clone(),
                            message_id: id.clone(),
                            emoji,
                            present,
                        },
                    )
                    .await;
                }
            }
            _ => {}
        },
        _ => {}
    }
}

fn typing_event(
    peer: PeerId,
    action: grammers_client::tl::enums::SendMessageAction,
) -> ProviderEvent {
    let is_typing = !matches!(
        action,
        grammers_client::tl::enums::SendMessageAction::SendMessageCancelAction
    );
    ProviderEvent::Typing {
        platform: Platform::Telegram,
        room_id: RoomId::new(peer.to_string()),
        is_typing,
        // Telegram's raw typing updates carry no sender name; the UI falls
        // back to the room name.
        name: None,
    }
}

/// The body of one grammers message as a [`UnifiedMessage`], or `None` when
/// it carries neither text nor a peer-able id. Shared by the update, history
/// and send-ack paths.
fn message_body(message: &Message) -> Option<UnifiedMessage> {
    media::remember(message);
    let room_id = RoomId::new(message.peer_id().to_string());
    let id = MessageId::new(message.id().to_string());
    let timestamp = message.date().as_millisecond();
    let content = if message.text().is_empty() {
        MessageContent::Unsupported
    } else {
        MessageContent::Text(message.text().to_owned())
    };
    let outgoing = message.outgoing();
    let mut unified = UnifiedMessage::new(
        Platform::Telegram,
        room_id,
        id,
        timestamp,
        outgoing,
        content,
    );
    unified.set_media(media::media_ref(message));
    // Item 9: the server-side reaction set rides on the message itself.
    let raw_reactions = match &message.raw {
        grammers_client::tl::enums::Message::Message(inner) => inner.reactions.as_ref(),
        _ => None,
    };
    unified.set_reactions(reaction_emojis(raw_reactions));
    if outgoing {
        // Telegram accepted the send; delivery/read arrive as receipt updates.
        unified.advance_status(MessageStatus::Sent);
    } else if let Some(sender) = message.sender() {
        unified.set_sender_id(Some(RoomId::new(sender.id().to_string())));
        if let Some(name) = peer_sender_name(sender) {
            // Group/channel authors are shown by name, never by a raw id.
            unified.set_sender_name(Some(name));
        }
    }
    Some(unified)
}

fn message_event(message: &Message) -> Option<ProviderEvent> {
    message_body(message).map(|unified| ProviderEvent::MessageReceived { message: unified })
}

/// Item 9: the emoji set a grammers message or reaction update carries.
/// Custom-emoji and paid reactions carry no emoticon string and are skipped.
fn reaction_emojis(
    reactions: Option<&grammers_client::tl::enums::MessageReactions>,
) -> Vec<String> {
    let Some(grammers_client::tl::enums::MessageReactions::Reactions(inner)) = reactions else {
        return Vec::new();
    };
    inner
        .results
        .iter()
        .filter_map(|count| match count {
            grammers_client::tl::enums::ReactionCount::Count(count) => match &count.reaction {
                grammers_client::tl::enums::Reaction::Emoji(emoji) => {
                    Some(emoji.emoticon.clone())
                }
                _ => None,
            },
        })
        .collect()
}

/// Item 9: bounded last-seen reaction sets per message, so
/// `updateMessageReactions` (the full aggregated set) can be diffed into
/// per-emoji add/remove events. Past the cap the oldest entries are dropped,
/// so memory cannot grow with the chat history (BLUEPRINT 7D).
#[derive(Default)]
struct ReactionSeen {
    sets: BTreeMap<MessageId, Vec<String>>,
}

const REACTION_SEEN_CAP: usize = 4096;

impl ReactionSeen {
    /// The per-emoji changes between the remembered set and `next`, then
    /// remembers `next`. Pure per message: one message's set never informs
    /// another's diff.
    fn diff(&mut self, id: &MessageId, next: &[String]) -> Vec<(String, bool)> {
        let previous = self.sets.get(id).cloned().unwrap_or_default();
        let mut changes = Vec::new();
        for emoji in next {
            if !previous.contains(emoji) {
                changes.push((emoji.clone(), true));
            }
        }
        for emoji in &previous {
            if !next.contains(emoji) {
                changes.push((emoji.clone(), false));
            }
        }
        self.sets.insert(id.clone(), next.to_vec());
        while self.sets.len() > REACTION_SEEN_CAP {
            let Some(oldest) = self.sets.keys().next().cloned() else {
                break;
            };
            self.sets.remove(&oldest);
        }
        changes
    }
}

async fn handle_auth(
    client: &Client,
    config: &TelegramConfig,
    input: AuthInput,
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    auth: &mut AuthSession,
) {
    match input {
        AuthInput::Phone(phone) => {
            let phone = phone.trim().to_owned();
            if phone.is_empty() {
                let _ = emit_auth(events, wake, chat_core::AuthState::WaitingForPhone).await;
                return;
            }
            match client.request_login_code(&phone, &config.api_hash).await {
                Ok(token) => {
                    auth.login = Some(token);
                    auth.password = None;
                    let _ = emit_auth(events, wake, chat_core::AuthState::WaitingForCode).await;
                }
                Err(error) => {
                    let _ = emit_auth_detail(
                        events,
                        wake,
                        chat_core::AuthState::Error,
                        Some(format!("request_login_code failed: {error}")),
                    )
                    .await;
                }
            }
        }
        AuthInput::Code(code) => {
            let Some(token) = auth.login.as_ref() else {
                let _ = emit_auth_detail(
                    events,
                    wake,
                    chat_core::AuthState::Error,
                    Some(String::from("no login token; request a code first")),
                )
                .await;
                return;
            };
            match client.sign_in(token, &code).await {
                Ok(_) => {
                    auth.password = None;
                    auth.pending_connect = true;
                    let _ = emit_auth(events, wake, chat_core::AuthState::Connected).await;
                }
                Err(SignInError::PasswordRequired(token)) => {
                    auth.password = Some(token);
                    let _ = emit_auth(events, wake, chat_core::AuthState::WaitingForPassword).await;
                }
                Err(SignInError::InvalidCode) => {
                    let _ = emit_auth(events, wake, chat_core::AuthState::WaitingForCode).await;
                }
                Err(SignInError::InvalidPassword(token)) => {
                    auth.password = Some(token);
                    let _ = emit_auth(events, wake, chat_core::AuthState::WaitingForPassword).await;
                }
                Err(SignInError::SignUpRequired | SignInError::Other(_)) => {
                    let _ = emit_auth_detail(
                        events,
                        wake,
                        chat_core::AuthState::Error,
                        Some(String::from("telegram refused the sign-in code")),
                    )
                    .await;
                }
            }
        }
        AuthInput::Password(attempt) => {
            let Some(token) = auth.password.take() else {
                let _ = emit_auth_detail(
                    events,
                    wake,
                    chat_core::AuthState::Error,
                    Some(String::from("no password challenge; enter the code first")),
                )
                .await;
                return;
            };
            match client.check_password(token, attempt.as_bytes()).await {
                Ok(_) => {
                    auth.pending_connect = true;
                    let _ = emit_auth(events, wake, chat_core::AuthState::Connected).await;
                }
                Err(SignInError::InvalidPassword(token)) => {
                    auth.password = Some(token);
                    let _ = emit_auth(events, wake, chat_core::AuthState::WaitingForPassword).await;
                }
                Err(error) => {
                    let _ = emit_auth_detail(
                        events,
                        wake,
                        chat_core::AuthState::Error,
                        Some(format!("check_password failed: {error}")),
                    )
                    .await;
                }
            }
        }
    }
}

async fn emit_auth(
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    state: chat_core::AuthState,
) -> bool {
    emit_auth_detail(events, wake, state, None).await
}

async fn emit_auth_detail(
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    state: chat_core::AuthState,
    detail: Option<String>,
) -> bool {
    emit(
        events,
        wake,
        ProviderEvent::AuthChanged {
            platform: Platform::Telegram,
            state,
            detail,
            flow_id: None,
        },
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn send_text(
    client: &Client,
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    peers: &BTreeMap<RoomId, PeerRef>,
    room: &RoomId,
    text: &str,
    reply_to: Option<&MessageId>,
    req_id: MessageId,
) {
    let Some(peer) = peers.get(room).copied() else {
        // Unknown peer: report a visible failure against the real local id
        // instead of dropping the send silently.
        let _ = emit(
            events,
            wake,
            ProviderEvent::MessageStatusUpdated {
                platform: Platform::Telegram,
                room_id: room.clone(),
                message_id: req_id,
                status: MessageStatus::Failed,
            },
        )
        .await;
        return;
    };
    let mut input = InputMessage::new().text(text);
    if let Some(reply) = reply_to
        && let Ok(reply_id) = reply.as_str().parse::<i32>()
    {
        input = input.reply_to(Some(reply_id));
    }
    match client.send_message(peer, input).await {
        Ok(message) => {
            if let Some(body) = message_body(&message) {
                let _ = emit(
                    events,
                    wake,
                    ProviderEvent::SendAck {
                        platform: Platform::Telegram,
                        room_id: room.clone(),
                        req_id,
                        otid: None,
                        message: body,
                    },
                )
                .await;
            }
        }
        Err(_) => {
            let _ = emit(
                events,
                wake,
                ProviderEvent::MessageStatusUpdated {
                    platform: Platform::Telegram,
                    room_id: room.clone(),
                    message_id: req_id,
                    status: MessageStatus::Failed,
                },
            )
            .await;
        }
    }
}

/// T-29: the visible failure of one send, against its request id.
async fn emit_send_failed(
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    room: RoomId,
    req_id: MessageId,
) {
    let _ = emit(
        events,
        wake,
        ProviderEvent::MessageStatusUpdated {
            platform: Platform::Telegram,
            room_id: room,
            message_id: req_id,
            status: MessageStatus::Failed,
        },
    )
    .await;
}

/// T-29: upload one file and send it as a document. The ack carries the
/// provider's server id plus the local file name/size/path, so a Failed file
/// row can retry from the same path.
#[allow(clippy::too_many_arguments)]
async fn send_file(
    client: &Client,
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    peers: &BTreeMap<RoomId, PeerRef>,
    room: &RoomId,
    path: &Path,
    reply_to: Option<&MessageId>,
    req_id: MessageId,
) {
    let Some(peer) = peers.get(room).copied() else {
        emit_send_failed(events, wake, room.clone(), req_id).await;
        return;
    };
    let Ok(uploaded) = client.upload_file(path).await else {
        emit_send_failed(events, wake, room.clone(), req_id).await;
        return;
    };
    let mut input = InputMessage::new().document(uploaded);
    if let Some(reply) = reply_to
        && let Ok(reply_id) = reply.as_str().parse::<i32>()
    {
        input = input.reply_to(Some(reply_id));
    }
    match client.send_message(peer, input).await {
        Ok(message) => {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| String::from("file"));
            let size = std::fs::metadata(path).map_or(0, |meta| meta.len());
            let mut body = UnifiedMessage::new(
                Platform::Telegram,
                room.clone(),
                MessageId::new(message.id().to_string()),
                message.date().as_millisecond(),
                true,
                MessageContent::File {
                    name,
                    size,
                    path: Some(path.to_string_lossy().into_owned()),
                },
            );
            body.advance_status(MessageStatus::Sent);
            let _ = emit(
                events,
                wake,
                ProviderEvent::SendAck {
                    platform: Platform::Telegram,
                    room_id: room.clone(),
                    req_id,
                    otid: None,
                    message: body,
                },
            )
            .await;
        }
        Err(_) => {
            emit_send_failed(events, wake, room.clone(), req_id).await;
        }
    }
}

/// T-29: one-shot typing/cancel action for one room.
async fn send_typing(
    client: &Client,
    peers: &BTreeMap<RoomId, PeerRef>,
    room: &RoomId,
    typing: bool,
) {
    let Some(peer) = peers.get(room).copied() else {
        return;
    };
    let action = ActionSender::new(client, peer);
    let result = if typing {
        action
            .oneshot(grammers_client::tl::enums::SendMessageAction::SendMessageTypingAction)
            .await
    } else {
        action
            .oneshot(grammers_client::tl::enums::SendMessageAction::SendMessageCancelAction)
            .await
    };
    // A dropped typing action is invisible; the UI throttle re-fires it.
    let _ = result;
}

/// Item 9: one emoji reaction on one Telegram message. `messages.SendReaction`
/// replaces the sender's own reactions, so `present` either sets the emoji or
/// clears the sender's set. A failure is invisible here: the local set already
/// converged through the reducer, and the next sync reconciles.
async fn set_reaction(
    client: &Client,
    peers: &BTreeMap<RoomId, PeerRef>,
    room: &RoomId,
    message_id: &MessageId,
    emoji: &str,
    present: bool,
) {
    let Some(peer) = peers.get(room).copied() else {
        return;
    };
    let Ok(id) = message_id.as_str().parse::<i32>() else {
        return;
    };
    let reactions = if present {
        InputReactions::emoticon(emoji)
    } else {
        InputReactions::remove()
    };
    let _ = client.send_reactions(peer, id, reactions).await;
}

#[allow(clippy::too_many_arguments)]
async fn fetch_history(
    client: &Client,
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    peers: &BTreeMap<RoomId, PeerRef>,
    seen_avatars: &mut AvatarSeen,
    room: &RoomId,
    before: Option<MessageId>,
    limit: u32,
) {
    let Some(peer) = peers.get(room).copied() else {
        let _ = emit(
            events,
            wake,
            ProviderEvent::HistoryFetchDone {
                platform: Platform::Telegram,
                room_id: room.clone(),
                rows: 0,
            },
        )
        .await;
        return;
    };
    let mut iterator = client.iter_messages(peer).limit(limit as usize);
    if let Some(before) = before
        && let Ok(offset) = before.as_str().parse::<i32>()
    {
        iterator = iterator.offset_id(offset);
    }
    let mut emitted = 0_u32;
    while emitted < limit {
        match iterator.next().await {
            Ok(Some(message)) => {
                if let Some(sender) = message.sender()
                    && !emit_peer_avatar(sender, events, wake, seen_avatars).await
                {
                    return;
                }
                if let Some(event) = message_event(&message) {
                    if !emit(events, wake, event).await {
                        return;
                    }
                    emitted = emitted.saturating_add(1);
                }
            }
            Ok(None) | Err(_) => break,
        }
    }
    let _ = emit(
        events,
        wake,
        ProviderEvent::HistoryFetchDone {
            platform: Platform::Telegram,
            room_id: room.clone(),
            rows: emitted,
        },
    )
    .await;
}
