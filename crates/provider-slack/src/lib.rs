#![forbid(unsafe_code)]
#![allow(async_fn_in_trait)]

//! Native Slack provider over `slack-morphism`.
//!
//! The provider owns the Socket Mode / Web API loop on a Tokio worker and
//! reports owned `ProviderEvent`s over a bounded mpsc(256) to the UI thread,
//! which is the only owner of `AppState` and SQLite. `send_text` is gated by
//! chat-core's `ConnectedToken` (L4). End users sign in with one click: the
//! OAuth flow in [`oauth`] opens the system browser, verifies the loopback
//! state, exchanges the code, and stores the tokens encrypted with
//! `session-crypto`. Developer app credentials (client id/secret, Socket Mode
//! app token) are baked or overridden, never committed. Notifications use the
//! existing `notify_decision` / live watermark path in the UI: Slack emits
//! plain `MessageReceived` events.

mod app;
pub mod media;
mod morphism;
mod oauth;

pub use app::{SlackAppConfig, SlackAppError, SlackCredSource, slack_cred_source};
pub use morphism::{
    MorphismTransport, classify_socket_error, dm_partner_avatar, event_message, history_message,
};
pub use oauth::{
    CALLBACK_READ_TIMEOUT, LOOPBACK_PORTS, OAuthError, OAuthEvent, OAuthState, RELAY_REDIRECT_URI,
    RedirectMode, StoredTokens, callback_counts, default_redirect_mode, delete_tokens,
    listener_should_stop, load_tokens,
    oauth_advance, oauth_state_for, oauth_state_matches, oauth_state_port, open_in_browser,
    pick_loopback_port, pkce_challenge, pkce_method, pkce_verifier_len_ok, redirect_uri_for,
    relay_destination, relay_port_allowed, run_flow, save_tokens,
};

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chat_core::{
    AuthState, AvatarRef, ChatProvider, ConnectedToken, CoreError, MediaError, MediaFetcher,
    MediaRef, MediaVariant, MessageId, Platform, ProviderEvent, Room, RoomId, UnifiedMessage,
};
use tokio::sync::mpsc;

/// Bounded provider -> UI channel (BLUEPRINT 7D).
pub const CHANNEL_CAPACITY: usize = 256;

/// Largest page `conversations.history` may request. Mirrors `100n` in
/// spec/LAWS.bend.
pub const HISTORY_PAGE_MAX: u32 = 100;

/// Wakes the rune event loop after an event is queued.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// Marker for the Slack platform capability token.
#[derive(Debug, Clone, Copy)]
pub struct SlackMark;

/// Auth outcome from the pure transition. Mirrors `SlackAuth` in spec/LAWS.bend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlackAuth {
    Connected,
    Disconnected,
    Error,
}

impl SlackAuth {
    fn to_state(self) -> AuthState {
        match self {
            Self::Connected => AuthState::Connected,
            Self::Disconnected => AuthState::Disconnected,
            Self::Error => AuthState::Error,
        }
    }
}

/// One-to-one Rust mirror of `slack_auth_transition` in spec/LAWS.bend.
///
/// LAW: slack_token_connects
/// LAW: slack_no_token_disconnects
/// LAW: slack_transport_failure_errors
pub fn slack_auth_transition(has_token: bool, transport_ok: bool) -> SlackAuth {
    match has_token {
        false => SlackAuth::Disconnected,
        true => match transport_ok {
            true => SlackAuth::Connected,
            false => SlackAuth::Error,
        },
    }
}

/// Reconnect delay ladder. Mirrors `SlackBackoff` in spec/LAWS.bend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlackBackoff {
    SB1,
    SB2,
    SB4,
    SB8,
    SB16,
    SB30,
}

impl SlackBackoff {
    pub fn millis(self) -> u64 {
        match self {
            Self::SB1 => 1_000,
            Self::SB2 => 2_000,
            Self::SB4 => 4_000,
            Self::SB8 => 8_000,
            Self::SB16 => 16_000,
            Self::SB30 => 30_000,
        }
    }
}

/// First delay after a successful connect is irrelevant; a dropped socket
/// starts the ladder at one second. Mirrors `slack_initial_backoff`.
///
/// LAW: slack_backoff_starts_small
pub fn slack_initial_backoff() -> SlackBackoff {
    SlackBackoff::SB1
}

/// Capped exponential growth for reconnect attempts. Mirrors
/// `slack_bump_backoff` in spec/LAWS.bend.
///
/// LAW: slack_backoff_doubles
/// LAW: slack_backoff_grows
/// LAW: slack_backoff_capped
pub fn slack_bump_backoff(current: SlackBackoff) -> SlackBackoff {
    match current {
        SlackBackoff::SB1 => SlackBackoff::SB2,
        SlackBackoff::SB2 => SlackBackoff::SB4,
        SlackBackoff::SB4 => SlackBackoff::SB8,
        SlackBackoff::SB8 => SlackBackoff::SB16,
        SlackBackoff::SB16 => SlackBackoff::SB30,
        SlackBackoff::SB30 => SlackBackoff::SB30,
    }
}

/// A successful connect resets the ladder. Mirrors `slack_backoff_after`.
///
/// LAW: slack_backoff_resets_on_connect
pub fn slack_backoff_after(connected: bool, current: SlackBackoff) -> SlackBackoff {
    match connected {
        true => slack_initial_backoff(),
        false => current,
    }
}

/// Honor Slack's `Retry-After`, floored at one second and capped at one hour.
/// Mirrors `slack_retry_after` in spec/LAWS.bend.
///
/// LAW: slack_retry_floor_one
/// LAW: slack_retry_honors_server
/// LAW: slack_retry_capped
pub fn slack_retry_after(server_seconds: u32) -> u32 {
    server_seconds.clamp(1, 3600)
}

/// Clamp a history request to Slack's `1..=100` range. Mirrors
/// `slack_history_limit` in spec/LAWS.bend.
///
/// LAW: slack_history_zero_is_one
/// LAW: slack_history_keeps
/// LAW: slack_history_caps
pub fn slack_history_limit(requested: u32) -> u32 {
    requested.clamp(1, HISTORY_PAGE_MAX)
}

/// Errors are classified before any retry decision. Mirrors
/// `SlackErrorKind` in spec/LAWS.bend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlackErrorKind {
    AuthFatal,
    Transport,
    RateLimit,
}

/// Retry policy class. Mirrors `SlackErrorClass` in spec/LAWS.bend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlackErrorClass {
    Fatal,
    Retryable,
    RetryAfter,
}

/// One-to-one Rust mirror of `slack_error_class` in spec/LAWS.bend. Called by
/// `map_error` and `SlackError::class`, so a raw Slack error cannot skip the
/// fatal/retryable/rate-limit split.
///
/// LAW: slack_auth_error_is_fatal
/// LAW: slack_transport_error_is_retryable
/// LAW: slack_rate_limit_is_retry_after
pub fn slack_error_class(kind: SlackErrorKind) -> SlackErrorClass {
    match kind {
        SlackErrorKind::AuthFatal => SlackErrorClass::Fatal,
        SlackErrorKind::Transport => SlackErrorClass::Retryable,
        SlackErrorKind::RateLimit => SlackErrorClass::RetryAfter,
    }
}

/// Whether the class may enter a retry/backoff path. Fatal auth errors never
/// retry. Mirrors `slack_should_retry` in spec/LAWS.bend.
///
/// LAW: slack_fatal_does_not_retry
/// LAW: slack_transport_retries
/// LAW: slack_rate_limit_retries
pub fn slack_should_retry(class: SlackErrorClass) -> bool {
    match class {
        SlackErrorClass::Fatal => false,
        SlackErrorClass::Retryable | SlackErrorClass::RetryAfter => true,
    }
}

/// A dropped socket reports Disconnected before reconnect. Mirrors
/// `slack_socket_disconnect_state` in spec/LAWS.bend.
///
/// LAW: slack_socket_disconnect_emits
pub fn slack_socket_disconnect_state() -> SlackAuth {
    SlackAuth::Disconnected
}

/// What a Socket Mode error actually is. Mirrors `SlackSocketError` in
/// spec/LAWS.bend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlackSocketError {
    /// A frame that did not deserialize (usually an event type this
    /// slack-morphism version does not know yet). Harmless.
    Parse,
    /// A real WebSocket/transport failure.
    Transport,
}

/// What the provider should do with a Socket Mode error. Mirrors
/// `SlackSocketAction` in spec/LAWS.bend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlackSocketAction {
    Ignore,
    Reconnect,
}

/// One-to-one Rust mirror of `slack_socket_error_class` in spec/LAWS.bend.
/// Called by the real error handler in `morphism::socket_error`, so an
/// unparseable/unknown event can never be turned into a reconnect.
///
/// LAW: slack_unknown_event_ignored
/// LAW: slack_socket_error_reconnects
pub fn slack_socket_error_class(kind: SlackSocketError) -> SlackSocketAction {
    match kind {
        SlackSocketError::Parse => SlackSocketAction::Ignore,
        SlackSocketError::Transport => SlackSocketAction::Reconnect,
    }
}

/// Whether a queued Socket Mode signal survives a reconnect. A failure from
/// the socket that `connect` replaced is stale and never moves the slot
/// again; a live socket's failure still disconnects, and messages always
/// survive because they are content, not socket health. Mirrors
/// `socket_signal_kept` in spec/LAWS.bend. Called by
/// `MorphismTransport::connect`'s signal drain.
///
/// LAW: slack_stale_failure_dropped
/// LAW: slack_live_failure_kept
/// LAW: slack_message_always_kept
pub fn socket_signal_kept(is_failed: bool, socket_replaced: bool) -> bool {
    !(is_failed && socket_replaced)
}

/// Failures inside the provider.
#[derive(Debug, thiserror::Error)]
pub enum SlackError {
    #[error(
        "no Slack token: sign in with Slack, or set CHATMUX_SLACK_TOKEN (or SLACK_BOT_TOKEN / SLACK_USER_TOKEN)"
    )]
    MissingToken,
    #[error("slack app config: {0}")]
    Config(String),
    #[error("slack auth failed: {detail}")]
    Fatal { detail: String },
    #[error("slack transport: {detail}")]
    Retryable { detail: String },
    #[error("slack rate limited: retry after {retry_after}s")]
    RateLimited { retry_after: u32 },
    #[error("slack command queue is full")]
    QueueFull,
}

impl SlackError {
    pub fn kind(&self) -> SlackErrorKind {
        match self {
            Self::Fatal { .. } | Self::MissingToken | Self::Config(_) => SlackErrorKind::AuthFatal,
            Self::RateLimited { .. } => SlackErrorKind::RateLimit,
            Self::Retryable { .. } | Self::QueueFull => SlackErrorKind::Transport,
        }
    }

    pub fn class(&self) -> SlackErrorClass {
        slack_error_class(self.kind())
    }
}

/// Loaded Slack credentials. Never persisted and never formatted.
#[derive(Clone)]
pub struct SlackConfig {
    pub(crate) token: String,
    pub(crate) app_token: Option<String>,
}

impl std::fmt::Debug for SlackConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlackConfig")
            .field("token", &"<redacted>")
            .field("app_token", &self.app_token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl SlackConfig {
    /// Build a config from explicit values (tests, embedders). The token is
    /// held in memory only.
    pub fn new(token: impl Into<String>, app_token: Option<String>) -> Self {
        Self {
            token: token.into(),
            app_token: app_token.filter(|value| !value.trim().is_empty()),
        }
    }

    /// Resolve the token for a developer run: an explicit env token wins, then
    /// the stored OAuth result. The OAuth result is encrypted by `oauth`; no
    /// token is ever read from a tracked file.
    pub fn load() -> Result<Self, SlackError> {
        let app = SlackAppConfig::load().map_err(|error| SlackError::Config(error.to_string()))?;
        let stored = load_tokens(&app.tokens_path())
            .map_err(|error| SlackError::Config(error.to_string()))?;
        // Release builds use only the stored OAuth token; env overrides are a
        // debug-only developer convenience.
        let token = runtime_token().or_else(|| stored.map(|tokens| tokens.access_token));
        let token = token.ok_or(SlackError::MissingToken)?;
        Ok(Self {
            token,
            app_token: app.app_token,
        })
    }
}

/// First non-empty token from env, ignoring blank values. Socket Mode needs a
/// second app-level token; the bot/user token is the API capability.
///
/// `debug` is `cfg!(debug_assertions)` at the real call site; a release build
/// never consults the env, so a stray variable cannot replace the signed-in
/// account.
pub fn resolve_token(debug: bool, env: impl Fn(&str) -> Option<String>) -> Option<String> {
    if !debug {
        return None;
    }
    first_env(
        env,
        &[
            "CHATMUX_SLACK_TOKEN",
            "SLACK_BOT_TOKEN",
            "SLACK_USER_TOKEN",
        ],
    )
}

/// The real token override path: env in debug builds, nothing in release.
fn runtime_token() -> Option<String> {
    #[cfg(debug_assertions)]
    {
        resolve_token(true, |key| std::env::var(key).ok())
    }
    #[cfg(not(debug_assertions))]
    {
        resolve_token(false, |_| None)
    }
}

fn first_env(env: impl Fn(&str) -> Option<String>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| env(key).filter(|value| !value.trim().is_empty()))
        .map(|value| value.trim().to_owned())
}

/// Everything the UI can ask the Slack worker to do.
#[derive(Debug)]
pub enum SlackCommand {
    SendText {
        room: RoomId,
        text: String,
        /// T-29: the message being replied to (a Slack thread root ts).
        reply_to: Option<MessageId>,
        req_id: MessageId,
    },
    /// T-29: upload and send one file.
    SendFile {
        room: RoomId,
        path: PathBuf,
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
    /// Item 9: set or clear one emoji reaction on one message.
    SetReaction {
        room: RoomId,
        message_id: MessageId,
        emoji: String,
        present: bool,
    },
    /// Start the one-click OAuth flow (system browser + loopback listener).
    SignIn,
    /// Forget the stored OAuth tokens and disconnect.
    SignOut,
}

/// Item 9: one inbound signal from the transport — a message, or a remote
/// reaction change (`reaction_added` / `reaction_removed`). The session loop
/// turns each into its `ProviderEvent`.
#[derive(Debug, Clone)]
pub enum SlackInbound {
    Message(UnifiedMessage),
    Reaction {
        room: RoomId,
        message_id: MessageId,
        emoji: String,
        present: bool,
    },
}

/// Late-bound `MediaFetcher` populated once the Slack OAuth/bot token connects.
#[derive(Clone, Default)]
pub struct SlackFetcherHandle {
    token: Arc<Mutex<Option<String>>>,
}

impl SlackFetcherHandle {
    pub fn new() -> Self {
        Self::default()
    }

    fn set_token(&self, token: Option<String>) {
        if let Ok(mut guard) = self.token.lock() {
            *guard = token;
        }
    }
}

impl std::fmt::Debug for SlackFetcherHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlackFetcherHandle")
            .field(
                "ready",
                &self.token.lock().map(|guard| guard.is_some()).unwrap_or(false),
            )
            .finish()
    }
}

impl MediaFetcher for SlackFetcherHandle {
    fn fetch(
        &self,
        media: &MediaRef,
        variant: MediaVariant,
        destination: &Path,
        progress: &mut dyn FnMut(u64, u64),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<u64, MediaError> {
        let token = self
            .token
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .ok_or_else(|| MediaError::Failed(String::from("Slack client is not ready yet")))?;
        media::SlackFetcher::new(token).fetch(media, variant, destination, progress, cancelled)
    }
}

/// UI-side handle. Cheap to clone; all calls enqueue on the bounded channel.
#[derive(Debug, Clone)]
pub struct SlackProvider {
    commands: mpsc::Sender<SlackCommand>,
    fetcher: SlackFetcherHandle,
}

impl SlackProvider {
    pub fn new(commands: mpsc::Sender<SlackCommand>) -> Self {
        Self {
            commands,
            fetcher: SlackFetcherHandle::new(),
        }
    }

    pub fn with_fetcher(
        commands: mpsc::Sender<SlackCommand>,
        fetcher: SlackFetcherHandle,
    ) -> Self {
        Self { commands, fetcher }
    }

    pub fn fetcher(&self) -> Arc<dyn MediaFetcher> {
        Arc::new(self.fetcher.clone())
    }

    pub fn fetch_history(
        &self,
        room: RoomId,
        before: Option<MessageId>,
        limit: u32,
    ) -> Result<(), SlackError> {
        self.commands
            .try_send(SlackCommand::FetchHistory {
                room,
                before,
                limit,
            })
            .map_err(|_| SlackError::QueueFull)
    }

    pub fn mark_read(&self, room: RoomId) -> Result<(), SlackError> {
        self.commands
            .try_send(SlackCommand::MarkRead { room })
            .map_err(|_| SlackError::QueueFull)
    }

    /// Opens the system browser and completes the loopback OAuth flow.
    pub fn sign_in(&self) -> Result<(), SlackError> {
        self.commands
            .try_send(SlackCommand::SignIn)
            .map_err(|_| SlackError::QueueFull)
    }

    /// Deletes the stored OAuth tokens and returns to the sign-in panel.
    pub fn sign_out(&self) -> Result<(), SlackError> {
        self.commands
            .try_send(SlackCommand::SignOut)
            .map_err(|_| SlackError::QueueFull)
    }
}

/// L4: sending is impossible without a `ConnectedToken` issued by chat-core.
impl ChatProvider for SlackProvider {
    type Platform = SlackMark;

    const SUPPORTS_FILES: bool = true;

    fn send_text(
        &self,
        token: &ConnectedToken<'_, Self::Platform>,
        room: &RoomId,
        text: &str,
        reply_to: Option<&MessageId>,
    ) -> Result<MessageId, CoreError> {
        if token.platform() != Platform::Slack {
            return Err(CoreError::NotConnected(token.platform()));
        }
        let req_id = next_req_id();
        self.commands
            .try_send(SlackCommand::SendText {
                room: room.clone(),
                text: text.to_owned(),
                reply_to: reply_to.cloned(),
                req_id: req_id.clone(),
            })
            .map_err(|_| CoreError::Provider(String::from("slack command queue is full")))?;
        Ok(req_id)
    }

    fn send_file(
        &self,
        token: &ConnectedToken<'_, Self::Platform>,
        room: &RoomId,
        path: &Path,
    ) -> Result<MessageId, CoreError> {
        if token.platform() != Platform::Slack {
            return Err(CoreError::NotConnected(token.platform()));
        }
        let req_id = next_req_id();
        self.commands
            .try_send(SlackCommand::SendFile {
                room: room.clone(),
                path: path.to_path_buf(),
                req_id: req_id.clone(),
            })
            .map_err(|_| CoreError::Provider(String::from("slack command queue is full")))?;
        Ok(req_id)
    }

    /// Item 9: Slack reactions are first-class (`reactions.add` /
    /// `reactions.remove`, `reaction_added` / `reaction_removed` events).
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
        if token.platform() != Platform::Slack {
            return Err(CoreError::NotConnected(token.platform()));
        }
        self.commands
            .try_send(SlackCommand::SetReaction {
                room: room.clone(),
                message_id: message_id.clone(),
                emoji: emoji.to_owned(),
                present,
            })
            .map_err(|_| CoreError::Provider(String::from("slack command queue is full")))
    }
}

fn next_req_id() -> MessageId {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    MessageId::new(format!(
        "slack-req-{}",
        SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

/// The network boundary. The real implementation uses `slack-morphism`; the
/// smoke uses an offline fake, so no test needs a Slack workspace or network.
pub trait SlackTransport {
    async fn connect(&mut self) -> Result<(), SlackError>;
    async fn rooms(&mut self) -> Result<Vec<Room>, SlackError>;
    async fn history(
        &mut self,
        room: &RoomId,
        before: Option<&MessageId>,
        limit: u32,
    ) -> Result<Vec<UnifiedMessage>, SlackError>;
    async fn send_text(
        &mut self,
        room: &RoomId,
        text: &str,
        reply_to: Option<&MessageId>,
    ) -> Result<UnifiedMessage, SlackError>;
    /// T-29: upload and send one file as a Slack file message.
    async fn send_file(&mut self, room: &RoomId, path: &Path) -> Result<UnifiedMessage, SlackError>;
    async fn next_message(&mut self) -> Result<Option<SlackInbound>, SlackError>;
    /// Item 9: set or clear one emoji reaction (reactions.add / reactions.remove).
    async fn set_reaction(
        &mut self,
        room: &RoomId,
        message_id: &MessageId,
        emoji: &str,
        present: bool,
    ) -> Result<(), SlackError>;

    async fn mark_read(&mut self, _room: &RoomId) -> Result<(), SlackError> {
        Ok(())
    }

    async fn take_avatars(&mut self) -> Vec<AvatarRef> {
        Vec::new()
    }
}

/// Why a connected session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEnd {
    /// The user signed out; the stored tokens are gone.
    SignedOut,
    /// The UI dropped its command handle.
    Closed,
}

/// Drive the provider for the whole app lifetime: connect when a token is
/// available, otherwise wait for the one-click OAuth sign-in. A revoked token
/// deletes the stored result and returns to the same sign-in state.
pub async fn run(
    app: SlackAppConfig,
    events: mpsc::Sender<ProviderEvent>,
    commands: mpsc::Receiver<SlackCommand>,
    wake: Wake,
) -> Result<(), SlackError> {
    run_with_fetcher(app, events, commands, wake, SlackFetcherHandle::new()).await
}

/// Variant of [`run`] that populates a [`SlackFetcherHandle`] once authenticated.
pub async fn run_with_fetcher(
    app: SlackAppConfig,
    events: mpsc::Sender<ProviderEvent>,
    mut commands: mpsc::Receiver<SlackCommand>,
    wake: Wake,
    fetcher: SlackFetcherHandle,
) -> Result<(), SlackError> {
    let tokens_path = app.tokens_path();
    loop {
        let stored = match load_tokens(&tokens_path) {
            Ok(tokens) => tokens,
            Err(error) => {
                let _ = emit_auth(&events, &wake, SlackAuth::Error, Some(error.to_string())).await;
                None
            }
        };
        let token = runtime_token().or_else(|| stored.map(|tokens| tokens.access_token));
        if let Some(token) = token {
            fetcher.set_token(Some(token.clone()));
            let config = SlackConfig {
                token,
                app_token: app.app_token.clone(),
            };
            let transport = MorphismTransport::new(&config)?;
            match run_with(config, transport, events.clone(), &mut commands, wake.clone()).await {
                Ok(SessionEnd::Closed) => {
                    fetcher.set_token(None);
                    return Ok(());
                }
                Ok(SessionEnd::SignedOut) => {
                    fetcher.set_token(None);
                    let _ = delete_tokens(&tokens_path);
                }
                Err(error) if error.class() == SlackErrorClass::Fatal => {
                    fetcher.set_token(None);
                    // A revoked/expired token must not trap the user on an
                    // error screen: drop it and go back to sign-in.
                    let _ = delete_tokens(&tokens_path);
                    let _ = emit_auth(
                        &events,
                        &wake,
                        SlackAuth::Disconnected,
                        Some(String::from("Slack session expired. Sign in again.")),
                    )
                    .await;
                }
                Err(error) => {
                    fetcher.set_token(None);
                    return Err(error);
                }
            }
        } else {
            fetcher.set_token(None);
            let _ = emit_auth(
                &events,
                &wake,
                SlackAuth::Disconnected,
                Some(String::from("Sign in with Slack to continue.")),
            )
            .await;
        }

        // Disconnected: wait for the user to start (or cancel) sign-in.
        loop {
            match commands.recv().await {
                None => return Ok(()),
                Some(SlackCommand::SignIn) => {
                    let _ = emit_auth(
                        &events,
                        &wake,
                        SlackAuth::Disconnected,
                        Some(String::from("Opening your browser…")),
                    )
                    .await;
                    let opener = |url: &str| open_in_browser(url);
                    match run_flow(&app, &tokens_path, &opener).await {
                        Ok(_) => break,
                        Err(error) => {
                            let _ = emit_auth(
                                &events,
                                &wake,
                                SlackAuth::Error,
                                Some(error.to_string()),
                            )
                            .await;
                        }
                    }
                }
                Some(SlackCommand::SignOut) => {
                    let _ = delete_tokens(&tokens_path);
                    let _ = emit_auth(
                        &events,
                        &wake,
                        SlackAuth::Disconnected,
                        Some(String::from("Signed out.")),
                    )
                    .await;
                }
                // Sends, reads and history are meaningless before sign-in.
                Some(_) => {}
            }
        }
    }
}

/// Transport-agnostic loop: auth, room sync, commands, socket events and
/// reconnect/rate-limit backoff. One-to-one with the T-6 laws. Retry waits are
/// select-branch timers, never inline sleeps, so incoming Socket Mode events
/// keep draining while a command or connect is waiting.
pub async fn run_with<T: SlackTransport>(
    config: SlackConfig,
    mut transport: T,
    events: mpsc::Sender<ProviderEvent>,
    commands: &mut mpsc::Receiver<SlackCommand>,
    wake: Wake,
) -> Result<SessionEnd, SlackError> {
    let has_token = !config.token.trim().is_empty();
    if !has_token {
        let state = slack_auth_transition(false, false);
        let _ = emit_auth(&events, &wake, state, None).await;
        return Err(SlackError::MissingToken);
    }

    // Initial connect: fatal auth errors stop immediately; transport and rate
    // limit failures retry with the same capped backoff ladder as reconnects.
    let mut backoff = slack_initial_backoff();
    loop {
        match transport.connect().await {
            Ok(()) => {
                backoff = slack_backoff_after(true, backoff);
                let state = slack_auth_transition(true, true);
                let _ = emit_auth(&events, &wake, state, None).await;
                break;
            }
            Err(error) => {
                let state = slack_auth_transition(true, false);
                let detail = error.to_string();
                let _ = emit_auth(&events, &wake, state, Some(detail)).await;
                if !slack_should_retry(error.class()) {
                    return Err(error);
                }
                let seconds = retry_seconds(&error).unwrap_or(backoff.millis() / 1_000);
                tokio::time::sleep(Duration::from_secs(seconds)).await;
                backoff = slack_bump_backoff(backoff);
            }
        }
    }
    announce_rooms(&mut transport, &events, &wake).await;

    let mut reconnecting = false;
    let mut reconnect_due: Option<tokio::time::Instant> = None;
    let mut pending: Vec<PendingSend> = Vec::new();

    loop {
        let mut deadline = pending.iter().map(|send| send.due).min();
        if let Some(due) = reconnect_due {
            deadline = Some(deadline.map_or(due, |current| current.min(due)));
        }
        let timer = async {
            match deadline {
                Some(due) => tokio::time::sleep_until(due).await,
                None => std::future::pending::<()>().await,
            }
        };
        let step = tokio::select! {
            command = commands.recv() => Step::Command(command),
            result = transport.next_message(), if !reconnecting => Step::Message(result),
            _ = timer => Step::Timer,
        };
        match step {
            Step::Command(Some(SlackCommand::SendText {
                room,
                text,
                reply_to,
                req_id,
            })) => {
                match transport.send_text(&room, &text, reply_to.as_ref()).await {
                    Ok(message) => {
                        let _ = emit(
                            &events,
                            &wake,
                            ProviderEvent::SendAck {
                                platform: Platform::Slack,
                                room_id: room,
                                req_id,
                                otid: None,
                                message,
                            },
                        )
                        .await;
                    }
                    Err(error) => {
                        let class = error.class();
                        if slack_should_retry(class) {
                            let seconds =
                                retry_seconds(&error).unwrap_or(backoff.millis() / 1_000);
                            pending.push(PendingSend {
                                room,
                                text,
                                reply_to,
                                req_id,
                                due: tokio::time::Instant::now()
                                    + Duration::from_secs(seconds),
                            });
                        } else {
                            let _ = emit(
                                &events,
                                &wake,
                                ProviderEvent::MessageStatusUpdated {
                                    platform: Platform::Slack,
                                    room_id: room,
                                    message_id: req_id,
                                    status: chat_core::MessageStatus::Failed,
                                },
                            )
                            .await;
                            let detail = error.to_string();
                            let _ = emit_auth(&events, &wake, SlackAuth::Error, Some(detail)).await;
                        }
                    }
                }
            }
            Step::Command(Some(SlackCommand::SendFile { room, path, req_id })) => {
                match transport.send_file(&room, &path).await {
                    Ok(message) => {
                        let _ = emit(
                            &events,
                            &wake,
                            ProviderEvent::SendAck {
                                platform: Platform::Slack,
                                room_id: room,
                                req_id,
                                otid: None,
                                message,
                            },
                        )
                        .await;
                    }
                    Err(error) => {
                        let _ = emit(
                            &events,
                            &wake,
                            ProviderEvent::MessageStatusUpdated {
                                platform: Platform::Slack,
                                room_id: room,
                                message_id: req_id,
                                status: chat_core::MessageStatus::Failed,
                            },
                        )
                        .await;
                        let detail = error.to_string();
                        let _ = emit_auth(&events, &wake, SlackAuth::Error, Some(detail)).await;
                    }
                }
            }
            Step::Command(Some(SlackCommand::FetchHistory {
                room,
                before,
                limit,
            })) => {
                let limit = slack_history_limit(limit);
                let rows = match transport.history(&room, before.as_ref(), limit).await {
                    Ok(messages) => {
                        let mut rows = 0_u32;
                        for message in messages {
                            if !emit(&events, &wake, ProviderEvent::MessageReceived { message })
                                .await
                            {
                                return Ok(SessionEnd::Closed);
                            }
                            rows = rows.saturating_add(1);
                        }
                        announce_avatars(&mut transport, &events, &wake).await;
                        rows
                    }
                    Err(_) => 0,
                };
                let _ = emit(
                    &events,
                    &wake,
                    ProviderEvent::HistoryFetchDone {
                        platform: Platform::Slack,
                        room_id: room,
                        rows,
                    },
                )
                .await;
            }
            Step::Command(Some(SlackCommand::MarkRead { room })) => {
                let _ = transport.mark_read(&room).await;
            }
            Step::Command(Some(SlackCommand::SetReaction {
                room,
                message_id,
                emoji,
                present,
            })) => {
                // A failed reaction is invisible: the local set already
                // converged through the reducer, and the next sync
                // reconciles (the UI rolls back only on a queue failure).
                let _ = transport
                    .set_reaction(&room, &message_id, &emoji, present)
                    .await;
            }
            // Already connected: a duplicate sign-in click is a no-op.
            Step::Command(Some(SlackCommand::SignIn)) => {}
            Step::Command(Some(SlackCommand::SignOut)) => {
                let _ = emit_auth(
                    &events,
                    &wake,
                    SlackAuth::Disconnected,
                    Some(String::from("Signed out.")),
                )
                .await;
                return Ok(SessionEnd::SignedOut);
            }
            Step::Command(None) => return Ok(SessionEnd::Closed),
            Step::Message(Ok(Some(SlackInbound::Message(message)))) => {
                let _ = emit(&events, &wake, ProviderEvent::MessageReceived { message }).await;
                announce_avatars(&mut transport, &events, &wake).await;
            }
            // Item 9: a remote reaction change emits the same per-emoji event
            // every provider produces; the reducer merges it idempotently.
            Step::Message(Ok(Some(SlackInbound::Reaction {
                room,
                message_id,
                emoji,
                present,
            }))) => {
                let _ = emit(
                    &events,
                    &wake,
                    ProviderEvent::ReactionChanged {
                        platform: Platform::Slack,
                        room_id: room,
                        message_id,
                        emoji,
                        present,
                    },
                )
                .await;
            }
            Step::Message(Ok(None)) => return Ok(SessionEnd::Closed),
            // A dropped socket moves the slot to Disconnected, then reconnects
            // after the current backoff. Sleep before bumping, so the first
            // retry matches slack_backoff_starts_small (1 s).
            Step::Message(Err(error)) => {
                if !slack_should_retry(error.class()) {
                    let detail = error.to_string();
                    let _ = emit_auth(&events, &wake, SlackAuth::Error, Some(detail)).await;
                    return Ok(SessionEnd::Closed);
                }
                let state = slack_socket_disconnect_state();
                let detail = error.to_string();
                let _ = emit_auth(&events, &wake, state, Some(detail)).await;
                let seconds = retry_seconds(&error).unwrap_or(backoff.millis() / 1_000);
                reconnect_due =
                    Some(tokio::time::Instant::now() + Duration::from_secs(seconds));
                backoff = slack_bump_backoff(backoff);
                reconnecting = true;
            }
            Step::Timer => {
                let now = tokio::time::Instant::now();
                if reconnect_due.is_some_and(|due| due <= now) {
                    reconnect_due = None;
                    match transport.connect().await {
                        Ok(()) => {
                            backoff = slack_backoff_after(true, backoff);
                            let state = slack_auth_transition(true, true);
                            let _ = emit_auth(&events, &wake, state, None).await;
                            announce_rooms(&mut transport, &events, &wake).await;
                            reconnecting = false;
                        }
                        Err(error) => {
                            let detail = error.to_string();
                            let _ =
                                emit_auth(&events, &wake, SlackAuth::Error, Some(detail)).await;
                            if !slack_should_retry(error.class()) {
                                return Ok(SessionEnd::Closed);
                            }
                            let seconds =
                                retry_seconds(&error).unwrap_or(backoff.millis() / 1_000);
                            reconnect_due = Some(
                                tokio::time::Instant::now() + Duration::from_secs(seconds),
                            );
                            backoff = slack_bump_backoff(backoff);
                        }
                    }
                }
                let now = tokio::time::Instant::now();
                if let Some(index) = pending.iter().position(|send| send.due <= now) {
                    let send = pending.swap_remove(index);
                    match transport
                        .send_text(&send.room, &send.text, send.reply_to.as_ref())
                        .await
                    {
                        Ok(message) => {
                            let _ = emit(
                                &events,
                                &wake,
                                ProviderEvent::SendAck {
                                    platform: Platform::Slack,
                                    room_id: send.room,
                                    req_id: send.req_id,
                                    otid: None,
                                    message,
                                },
                            )
                            .await;
                        }
                        Err(error) => {
                            let class = error.class();
                            if slack_should_retry(class) {
                                let seconds =
                                    retry_seconds(&error).unwrap_or(backoff.millis() / 1_000);
                                pending.push(PendingSend {
                                    due: tokio::time::Instant::now()
                                        + Duration::from_secs(seconds),
                                    ..send
                                });
                            } else {
                                let _ = emit(
                                    &events,
                                    &wake,
                                    ProviderEvent::MessageStatusUpdated {
                                        platform: Platform::Slack,
                                        room_id: send.room,
                                        message_id: send.req_id,
                                        status: chat_core::MessageStatus::Failed,
                                    },
                                )
                                .await;
                                let detail = error.to_string();
                                let _ = emit_auth(
                                    &events,
                                    &wake,
                                    SlackAuth::Error,
                                    Some(detail),
                                )
                                .await;
                            }
                        }
                    }
                }
            }
        }
    }
}

#[allow(clippy::large_enum_variant)]
enum Step {
    Command(Option<SlackCommand>),
    Message(Result<Option<SlackInbound>, SlackError>),
    Timer,
}

/// A send that hit a retryable error, waiting for its timer branch.
struct PendingSend {
    room: RoomId,
    text: String,
    reply_to: Option<MessageId>,
    req_id: MessageId,
    due: tokio::time::Instant,
}

fn retry_seconds(error: &SlackError) -> Option<u64> {
    match error {
        SlackError::RateLimited { retry_after } => Some(u64::from(slack_retry_after(*retry_after))),
        _ => None,
    }
}

async fn announce_rooms<T: SlackTransport>(
    transport: &mut T,
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
) {
    if let Ok(rooms) = transport.rooms().await {
        for room in rooms {
            if !emit(events, wake, ProviderEvent::RoomUpserted { room }).await {
                return;
            }
        }
        announce_avatars(transport, events, wake).await;
    }
}

async fn announce_avatars<T: SlackTransport>(
    transport: &mut T,
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
) {
    for avatar in transport.take_avatars().await {
        if !emit(
            events,
            wake,
            ProviderEvent::AvatarUpserted {
                platform: Platform::Slack,
                owner: avatar.owner.clone(),
                avatar: Some(avatar),
            },
        )
        .await
        {
            return;
        }
    }
}

async fn emit(
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    event: ProviderEvent,
) -> bool {
    if events.send(event).await.is_err() {
        return false;
    }
    wake();
    true
}

async fn emit_auth(
    events: &mpsc::Sender<ProviderEvent>,
    wake: &Wake,
    state: SlackAuth,
    detail: Option<String>,
) -> bool {
    emit(
        events,
        wake,
        ProviderEvent::AuthChanged {
            platform: Platform::Slack,
            state: state.to_state(),
            detail,
            flow_id: None,
},
    )
    .await
}
