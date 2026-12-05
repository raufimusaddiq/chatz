#![forbid(unsafe_code)]

//! Native Telegram provider over grammers (pure-Rust MTProto).
//!
//! The provider owns the network/update loop on a Tokio worker and reports
//! owned \`ProviderEvent\`s over a bounded mpsc(256) to the UI thread, which is
//! the only owner of \`AppState\` and SQLite. \`send_text\` is gated by chat-core's
//! \`ConnectedToken\` (L4). Session data and API credentials live in the app data
//! directory, never in the repository.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chat_core::{
    AuthInput, ChatProvider, ConnectedToken, CoreError, MessageContent, MessageId, MessageStatus,
    Platform, ProviderEvent, Room, RoomId, UnifiedMessage,
};
use grammers_client::client::{LoginToken, PasswordToken, SignInError, UpdateStream};
use grammers_client::message::Message;
use grammers_client::peer::Peer;
use grammers_client::sender::{SenderPool, UpdatesConfiguration};
use grammers_client::session::types::{
    ChannelState, DcOption, PeerId, PeerInfo, PeerRef, UpdateState, UpdatesState,
};
use grammers_client::session::{BoxFuture, Session, SessionData};
use grammers_client::update::Update;
use grammers_client::{Client, InvocationError};
use serde::{Deserialize, Serialize};
use std::sync::Mutex;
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
        /// Local request id used to report a failure before the server assigns
        /// a message id. Never empty.
        req_id: MessageId,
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
pub const BAKED_API_ID: Option<&str> = option_env!("CHATZ_TG_API_ID");
pub const BAKED_API_HASH: Option<&str> = option_env!("CHATZ_TG_API_HASH");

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

/// Credential order: runtime env, then the app-data file, then the values baked
/// into the binary. Env and file are developer overrides; end users have none.
///
/// Inputs are explicit so the smoke can prove the order with fake values
/// without mutating the process environment.
pub fn resolve_credentials(
    data_dir: &Path,
    env: impl Fn(&str) -> Option<String>,
    baked: Option<(&str, &str)>,
) -> Result<(i32, String), TelegramError> {
    let env_value = |key: &str| env(key).filter(|value| !value.trim().is_empty());
    match (env_value("TG_API_ID"), env_value("TG_API_HASH")) {
        (Some(id), Some(hash)) => {
            return validate_credentials(&id, &hash, "TG_API_ID/TG_API_HASH");
        }
        (None, None) => {}
        _ => {
            return Err(TelegramError::Config(String::from(
                "set both TG_API_ID and TG_API_HASH, or neither",
            )));
        }
    }

    let path = data_dir.join("telegram.json");
    match std::fs::read_to_string(&path) {
        Ok(raw) => {
            let file: FileConfig = serde_json::from_str(&raw)
                .map_err(|error| TelegramError::Config(format!("telegram.json: {error}")))?;
            return validate_credentials(&file.api_id.to_string(), &file.api_hash, "telegram.json");
        }
        // No override file: fall through to the build-time pair.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(TelegramError::Io(error.to_string())),
    }

    match baked {
        Some((id, hash)) => validate_credentials(id, hash, "CHATZ_TG_API_ID/CHATZ_TG_API_HASH"),
        None => Err(TelegramError::MissingCredentials),
    }
}

impl TelegramConfig {
    /// Resolve credentials (env > file > baked) and locate the app data dir.
    pub fn load() -> Result<Self, TelegramError> {
        let data_dir = app_data_dir();
        let (api_id, api_hash) =
            resolve_credentials(&data_dir, |key| std::env::var(key).ok(), baked_pair())?;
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

/// UI-side handle. Cheap to clone; all calls enqueue on the bounded channel.
#[derive(Debug, Clone)]
pub struct TelegramProvider {
    commands: mpsc::Sender<TelegramCommand>,
}

impl TelegramProvider {
    pub fn new(commands: mpsc::Sender<TelegramCommand>) -> Self {
        Self { commands }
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

    fn send_text(
        &self,
        token: &ConnectedToken<'_, Self::Platform>,
        room: &RoomId,
        text: &str,
    ) -> Result<(), CoreError> {
        if token.platform() != Platform::Telegram {
            return Err(CoreError::NotConnected(token.platform()));
        }
        self.commands
            .try_send(TelegramCommand::SendText {
                room: room.clone(),
                text: text.to_owned(),
                req_id: next_req_id(),
            })
            .map_err(|_| CoreError::Provider(String::from("telegram command queue is full")))
    }
}

/// In-flight login state kept by the worker (never shared).
struct AuthSession {
    login: Option<LoginToken>,
    password: Option<PasswordToken>,
    pending_connect: bool,
}

/// Errors from the small JSON session file.
#[derive(Debug, thiserror::Error)]
pub enum SessionFileError {
    #[error("session lock poisoned")]
    Poisoned,
    #[error("session io: {0}")]
    Io(String),
    #[error("session json: {0}")]
    Json(String),
}

/// Serializable snapshot of everything grammers needs to resume a login.
#[derive(Serialize, Deserialize)]
struct SessionSnapshot {
    home_dc: i32,
    dc_options: Vec<DcOption>,
    peer_infos: Vec<PeerInfo>,
    updates_state: UpdatesState,
}

// DcOption carries the MTProto auth key. Never expose it through Debug.
impl std::fmt::Debug for SessionSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionSnapshot")
            .field("home_dc", &self.home_dc)
            .field("dc_options", &"<redacted>")
            .field("peer_infos", &self.peer_infos.len())
            .finish()
    }
}

impl Default for SessionSnapshot {
    fn default() -> Self {
        Self::from(SessionData::default())
    }
}

impl From<SessionData> for SessionSnapshot {
    fn from(data: SessionData) -> Self {
        Self {
            home_dc: data.home_dc,
            dc_options: data.dc_options.into_values().collect(),
            peer_infos: data.peer_infos.into_values().collect(),
            updates_state: data.updates_state,
        }
    }
}

/// File-backed session. grammers' SQLite storage pulls a second bundled libsql
/// SQLite into the binary, which collides at link time with chat-core's
/// rusqlite. A JSON snapshot of the same `SessionData` avoids that and still
/// survives a restart; it lives beside the config and is gitignored.
#[derive(Debug)]
struct FileSession {
    path: PathBuf,
    data: Mutex<SessionSnapshot>,
}

impl FileSession {
    fn open(path: PathBuf) -> Result<Self, SessionFileError> {
        let data = match std::fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str(&raw)
                .map_err(|error| SessionFileError::Json(error.to_string()))?,
            // A missing file is a fresh login. Any other read error (locked,
            // permission denied, ...) must fail loudly: treating it as empty
            // would let the next persist overwrite the real session and lose
            // the login.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                SessionSnapshot::default()
            }
            Err(error) => return Err(SessionFileError::Io(error.to_string())),
        };
        Ok(Self {
            path,
            data: Mutex::new(data),
        })
    }

    /// Crash-safe replace: write a sibling temp file, fsync it, then rename
    /// over the target. rename replaces atomically on Windows, so a crash
    /// leaves either the old session or the new one, never a truncated key.
    fn persist(&self, data: &SessionSnapshot) -> Result<(), SessionFileError> {
        let raw =
            serde_json::to_vec(data).map_err(|error| SessionFileError::Json(error.to_string()))?;
        let tmp = self.path.with_extension("session.tmp");
        {
            let mut file = std::fs::File::create(&tmp)
                .map_err(|error| SessionFileError::Io(error.to_string()))?;
            file.write_all(&raw)
                .map_err(|error| SessionFileError::Io(error.to_string()))?;
            file.sync_all()
                .map_err(|error| SessionFileError::Io(error.to_string()))?;
        }
        std::fs::rename(&tmp, &self.path).map_err(|error| SessionFileError::Io(error.to_string()))
    }
}

impl Session for FileSession {
    type Error = SessionFileError;

    fn home_dc_id(&self) -> Result<i32, SessionFileError> {
        Ok(self
            .data
            .lock()
            .map_err(|_| SessionFileError::Poisoned)?
            .home_dc)
    }

    fn set_home_dc_id(&self, dc_id: i32) -> BoxFuture<'_, Result<(), SessionFileError>> {
        Box::pin(async move {
            let mut data = self.data.lock().map_err(|_| SessionFileError::Poisoned)?;
            data.home_dc = dc_id;
            self.persist(&data)
        })
    }

    fn dc_option(&self, dc_id: i32) -> Result<Option<DcOption>, SessionFileError> {
        Ok(self
            .data
            .lock()
            .map_err(|_| SessionFileError::Poisoned)?
            .dc_options
            .iter()
            .find(|option| option.id == dc_id)
            .cloned())
    }

    fn set_dc_option(&self, dc_option: &DcOption) -> BoxFuture<'_, Result<(), SessionFileError>> {
        let option = dc_option.clone();
        Box::pin(async move {
            let mut data = self.data.lock().map_err(|_| SessionFileError::Poisoned)?;
            data.dc_options.retain(|known| known.id != option.id);
            data.dc_options.push(option);
            self.persist(&data)
        })
    }

    fn peer(&self, peer: PeerId) -> BoxFuture<'_, Result<Option<PeerInfo>, SessionFileError>> {
        Box::pin(async move {
            let data = self.data.lock().map_err(|_| SessionFileError::Poisoned)?;
            Ok(data
                .peer_infos
                .iter()
                .find(|info| info.id() == peer)
                .cloned())
        })
    }

    fn cache_peer(&self, peer: PeerInfo) -> BoxFuture<'_, Result<(), SessionFileError>> {
        Box::pin(async move {
            let mut data = self.data.lock().map_err(|_| SessionFileError::Poisoned)?;
            data.peer_infos.retain(|known| known.id() != peer.id());
            data.peer_infos.push(peer);
            self.persist(&data)
        })
    }

    fn updates_state(&self) -> BoxFuture<'_, Result<UpdatesState, SessionFileError>> {
        Box::pin(async move {
            Ok(self
                .data
                .lock()
                .map_err(|_| SessionFileError::Poisoned)?
                .updates_state
                .clone())
        })
    }

    fn set_update_state(&self, update: UpdateState) -> BoxFuture<'_, Result<(), SessionFileError>> {
        Box::pin(async move {
            let mut data = self.data.lock().map_err(|_| SessionFileError::Poisoned)?;
            match update {
                UpdateState::All(state) => data.updates_state = state,
                UpdateState::Primary { pts, date, seq } => {
                    data.updates_state.pts = pts;
                    data.updates_state.date = date;
                    data.updates_state.seq = seq;
                }
                UpdateState::Secondary { qts } => data.updates_state.qts = qts,
                UpdateState::Channel { id, pts } => {
                    data.updates_state.channels.retain(|state| state.id != id);
                    data.updates_state.channels.push(ChannelState { id, pts });
                }
            }
            self.persist(&data)
        })
    }
}

/// Drive the provider until the UI drops its handle.
pub async fn run(
    config: TelegramConfig,
    events: mpsc::Sender<ProviderEvent>,
    mut commands: mpsc::Receiver<TelegramCommand>,
    wake: Wake,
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
    let pool_task = tokio::spawn(runner.run());

    let mut updates = Some(updates);
    let mut stream: Option<UpdateStream> = None;
    let mut peers: BTreeMap<RoomId, PeerRef> = BTreeMap::new();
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
                },
            )
            .await
            {
                ensure_stream(&client, &mut updates, &mut stream).await;
                load_dialogs(&client, &events, &wake, &mut peers).await;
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
                    TelegramCommand::SendText { room, text, req_id } => {
                        send_text(&client, &events, &wake, &peers, &room, &text, req_id).await;
                    }
                    TelegramCommand::FetchHistory { room, before, limit } => {
                        fetch_history(&client, &events, &wake, &peers, &room, before, limit).await;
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
                    handle_update(update, &events, &wake, &mut peers).await;
                }
            }
        }

        if auth.pending_connect {
            auth.pending_connect = false;
            ensure_stream(&client, &mut updates, &mut stream).await;
            load_dialogs(&client, &events, &wake, &mut peers).await;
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

async fn load_dialogs(
    client: &Client,
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    peers: &mut BTreeMap<RoomId, PeerRef>,
) {
    let mut dialogs = client.iter_dialogs();
    let mut seen = 0_usize;
    while seen < 200 {
        match dialogs.next().await {
            Ok(Some(dialog)) => {
                push_room(dialog.peer(), events, wake, peers).await;
            }
            Ok(None) | Err(_) => break,
        }
        seen = seen.saturating_add(1);
    }
}

async fn push_room(
    peer: &Peer,
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    peers: &mut BTreeMap<RoomId, PeerRef>,
) {
    let room_id = RoomId::new(peer.id().to_string());
    let name = peer
        .name()
        .map_or_else(|| room_id.to_string(), str::to_owned);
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
}

async fn handle_update(
    update: Update,
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    peers: &mut BTreeMap<RoomId, PeerRef>,
) {
    match update {
        Update::NewMessage(message) | Update::MessageEdited(message) => {
            if let Some(peer) = message.peer() {
                push_room(peer, events, wake, peers).await;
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
    }
}

fn message_event(message: &Message) -> Option<ProviderEvent> {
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
    if outgoing {
        // Telegram accepted the send; delivery/read arrive as receipt updates.
        unified.advance_status(MessageStatus::Sent);
    }
    Some(ProviderEvent::MessageReceived { message: unified })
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
        },
    )
    .await
}

async fn send_text(
    client: &Client,
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    peers: &BTreeMap<RoomId, PeerRef>,
    room: &RoomId,
    text: &str,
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
    match client.send_message(peer, text).await {
        Ok(message) => {
            if let Some(event) = message_event(&message) {
                let _ = emit(events, wake, event).await;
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

async fn fetch_history(
    client: &Client,
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    peers: &BTreeMap<RoomId, PeerRef>,
    room: &RoomId,
    before: Option<MessageId>,
    limit: u32,
) {
    let Some(peer) = peers.get(room).copied() else {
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
}
