//! `slack-morphism` transport: Web API calls plus Socket Mode push events.
//!
//! This module is the only place the network library is touched. It maps Slack
//! models into owned chat-core values so the rest of the app sees the same
//! `ProviderEvent` stream as every other provider.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use chat_core::{
    AvatarRef, MessageContent, MessageId, MessageStatus, Platform, Room, RoomId, UnifiedMessage,
};
use slack_morphism::errors::{SlackClientError, SlackClientProtocolError};
use slack_morphism::prelude::*;
use tokio::sync::mpsc;

use crate::{
    CHANNEL_CAPACITY, SlackConfig, SlackError, SlackErrorClass, SlackErrorKind, SlackInbound,
    SlackSocketAction, SlackSocketError, SlackTransport, media, slack_error_class,
    slack_socket_error_class, socket_signal_kept,
};

/// Socket Mode listener type for the Hyper connector.
type SlackSocketListener = SlackClientSocketModeListener<SlackClientHyperHttpsConnector>;

/// Everything the socket layer can hand back to `run_with`.
#[allow(clippy::large_enum_variant)]
enum TransportSignal {
    Message {
        message: UnifiedMessage,
        avatar: Option<AvatarRef>,
    },
    /// Item 9: a remote reaction change (reaction_added / reaction_removed).
    Reaction {
        room: RoomId,
        message_id: MessageId,
        emoji: String,
        present: bool,
    },
    Failed(SlackError),
}

/// Callback context stored in the listener environment.
#[derive(Clone)]
struct SocketContext {
    signals: mpsc::Sender<TransportSignal>,
    self_user: Option<String>,
    self_bot: Option<String>,
    dropped: Arc<AtomicU64>,
    ignored: Arc<IgnoredEvents>,
}

/// At most this many distinct event types are remembered for once-per-type
/// logging. Past the cap we only count, so memory cannot grow with Slack's
/// ever-expanding type list (BLUEPRINT 7D bounded memory).
const IGNORED_TYPE_MAX: usize = 64;
/// Each remembered type name is truncated to this many chars. Char-safe, so a
/// hostile multi-byte name cannot be split.
const IGNORED_TYPE_KEY_CHARS: usize = 64;

/// Unparseable/unknown events are harmless, so they are only counted and
/// logged once per type (T-15). No state change, no reconnect.
///
/// Bounded: `count` is a single saturating `AtomicU64`, and `seen` holds at
/// most `IGNORED_TYPE_MAX` keys of at most `IGNORED_TYPE_KEY_CHARS` chars. No
/// per-type counters exist, so per-type state is bounded to one set entry.
#[derive(Default)]
struct IgnoredEvents {
    count: AtomicU64,
    seen: Mutex<HashSet<String>>,
}

impl IgnoredEvents {
    fn note(&self, event_type: &str) {
        let total = self
            .count
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        let key: String = event_type.chars().take(IGNORED_TYPE_KEY_CHARS).collect();
        let first = match self.seen.lock() {
            Ok(mut seen) => {
                !seen.contains(&key)
                    && seen.len() < IGNORED_TYPE_MAX
                    && seen.insert(key.clone())
            }
            Err(_) => false,
        };
        if first {
            eprintln!(
                "chatmux: slack ignored unknown event type `{key}` (total {total})"
            );
        }
    }
}

/// Max distinct users remembered for avatar fetches per session.
const MAX_KNOWN_USERS: usize = 2048;

/// Max queued avatar updates before older unseen items are dropped.
const MAX_PENDING_AVATARS: usize = 1024;

/// Real transport. The token is held in memory only.
pub struct MorphismTransport {
    client: Arc<SlackHyperClient>,
    token: SlackApiToken,
    app_token: Option<SlackApiToken>,
    self_user: Option<String>,
    self_bot: Option<String>,
    incoming_tx: mpsc::Sender<TransportSignal>,
    incoming: mpsc::Receiver<TransportSignal>,
    dropped: Arc<AtomicU64>,
    listener: Option<SlackSocketListener>,
    team_info: Option<SlackTeamInfo>,
    dm_rooms: BTreeSet<String>,
    known_users: BTreeSet<String>,
    pending_avatars: Vec<AvatarRef>,
}

impl std::fmt::Debug for MorphismTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MorphismTransport")
            .field("token", &"<redacted>")
            .field("app_token", &self.app_token.as_ref().map(|_| "<redacted>"))
            .field("self_user", &self.self_user)
            .field("listener", &self.listener.is_some())
            .finish()
    }
}

impl MorphismTransport {
    pub fn new(config: &SlackConfig) -> Result<Self, SlackError> {
        let connector = SlackClientHyperConnector::new()
            .map_err(|error| SlackError::Retryable {
                detail: error.to_string(),
            })?;
        let client = Arc::new(SlackClient::new(connector));
        let token = SlackApiToken::new(SlackApiTokenValue::from(config.token.clone()));
        let app_token = config
            .app_token
            .as_ref()
            .map(|value| SlackApiToken::new(SlackApiTokenValue::from(value.clone())));
        let (incoming_tx, incoming) = mpsc::channel(CHANNEL_CAPACITY);
        Ok(Self {
            client,
            token,
            app_token,
            self_user: None,
            self_bot: None,
            incoming_tx,
            incoming,
            dropped: Arc::new(AtomicU64::new(0)),
            listener: None,
            team_info: None,
            dm_rooms: BTreeSet::new(),
            known_users: BTreeSet::new(),
            pending_avatars: Vec::new(),
        })
    }

    fn push_avatar(&mut self, avatar: AvatarRef) {
        if self.pending_avatars.len() >= MAX_PENDING_AVATARS {
            return;
        }
        self.pending_avatars.push(avatar);
    }

    /// Drop the failure signals the replaced socket left queued: they would
    /// replay as another disconnect/reconnect cycle after the new socket is
    /// up. Messages are content and always survive.
    fn drain_stale_signals(&mut self) {
        // `connect` is replacing the socket, so every failure signal already
        // queued is stale (LAW: slack_stale_failure_dropped).
        let mut kept: Vec<TransportSignal> = Vec::new();
        while let Ok(signal) = self.incoming.try_recv() {
            let failed = matches!(signal, TransportSignal::Failed(_));
            if socket_signal_kept(failed, true) {
                kept.push(signal);
            }
        }
        for signal in kept {
            // The queue was just drained, so re-queueing cannot be full.
            let _ = self.incoming_tx.try_send(signal);
        }
    }

    fn record_user_avatar(&mut self, avatar: AvatarRef, room: Option<&RoomId>) {
        if self.known_users.len() >= MAX_KNOWN_USERS {
            self.known_users.clear();
        }
        self.known_users.insert(avatar.owner.as_str().to_owned());
        if let Some(room_id) = room
            && self.dm_rooms.contains(room_id.as_str())
            && let Some(dm_avatar) = dm_partner_avatar(self.self_user.as_deref(), room_id, &avatar)
        {
            self.push_avatar(dm_avatar);
        }
        self.push_avatar(avatar);
    }

    async fn fetch_user_avatar(&mut self, user_id: &str, room: Option<&RoomId>) {
        if user_id.is_empty() || self.known_users.contains(user_id) {
            return;
        }
        if self.known_users.len() >= MAX_KNOWN_USERS {
            self.known_users.clear();
        }
        self.known_users.insert(user_id.to_owned());
        let session = self.client.open_session(&self.token);
        let request = SlackApiUsersInfoRequest::new(SlackUserId(user_id.to_owned()));
        if let Ok(response) = session.users_info(&request).await
            && let Some(avatar) = media::user_avatar(&response.user)
        {
            self.record_user_avatar(avatar, room);
        }
    }

    async fn start_socket(&mut self) -> Result<(), SlackError> {
        let Some(app_token) = self.app_token.clone() else {
            return Ok(());
        };
        let context = SocketContext {
            signals: self.incoming_tx.clone(),
            self_user: self.self_user.clone(),
            self_bot: self.self_bot.clone(),
            dropped: self.dropped.clone(),
            ignored: Arc::new(IgnoredEvents::default()),
        };
        let environment = SlackClientEventsListenerEnvironment::new(self.client.clone());
        environment
            .user_state
            .write()
            .await
            .set_user_state(context);
        let environment = Arc::new(environment.with_error_handler(socket_error));
        let callbacks = SlackSocketModeListenerCallbacks::new().with_push_events(push_event);
        let listener = SlackClientSocketModeListener::new(
            &SlackClientSocketModeConfig::new(),
            environment,
            callbacks,
        );
        listener
            .listen_for(&app_token)
            .await
            .map_err(map_error)?;
        listener.start().await;
        self.listener = Some(listener);
        Ok(())
    }
}

impl SlackTransport for MorphismTransport {
    async fn connect(&mut self) -> Result<(), SlackError> {
        // Reconnect replaces the dead socket; the old listener owns background
        // WSS tasks, so shut them down before opening a replacement.
        if let Some(listener) = self.listener.take() {
            listener.shutdown().await;
        }
        // Failure signals the dead socket queued are stale from here on.
        self.drain_stale_signals();
        let session = self.client.open_session(&self.token);
        let auth = session.auth_test().await.map_err(map_error)?;
        self.self_user = Some(auth.user_id.0.clone());
        self.self_bot = auth.bot_id.as_ref().map(|bot| bot.0.clone());
        self.start_socket().await
    }

    async fn rooms(&mut self) -> Result<Vec<Room>, SlackError> {
        let session = self.client.open_session(&self.token);
        if self.team_info.is_none()
            && let Ok(team) = session.team_info(&SlackApiTeamInfoRequest::new()).await
        {
            self.team_info = Some(team.team);
        }
        let request = SlackApiConversationsListRequest::new()
            .with_limit(200_u16)
            .with_exclude_archived(true)
            .with_types(vec![
                SlackConversationType::Public,
                SlackConversationType::Private,
                SlackConversationType::Im,
                SlackConversationType::Mpim,
            ]);
        let response = session
            .conversations_list(&request)
            .await
            .map_err(map_error)?;
        let mut rooms = Vec::with_capacity(response.channels.len());
        for channel in &response.channels {
            let id = channel.id.0.clone();
            let room_id = RoomId::new(id.clone());
            if channel.flags.is_im == Some(true) {
                if self.dm_rooms.len() >= MAX_KNOWN_USERS {
                    self.dm_rooms.clear();
                }
                self.dm_rooms.insert(id.clone());
            } else if let Some(team) = self.team_info.as_ref()
                && let Some(avatar) = media::team_avatar(room_id.clone(), team)
            {
                self.push_avatar(avatar);
            }
            rooms.push(Room {
                id: room_id,
                platform: Platform::Slack,
                name: channel.name.clone().unwrap_or(id),
            });
        }
        Ok(rooms)
    }

    async fn history(
        &mut self,
        room: &RoomId,
        before: Option<&MessageId>,
        limit: u32,
    ) -> Result<Vec<UnifiedMessage>, SlackError> {
        let session = self.client.open_session(&self.token);
        let mut request = SlackApiConversationsHistoryRequest::new()
            .with_channel(SlackChannelId(room.as_str().to_owned()))
            .with_limit(u16::try_from(limit).unwrap_or(100));
        if let Some(before) = before {
            request = request.with_latest(SlackTs(before.as_str().to_owned()));
        }
        let response = session
            .conversations_history(&request)
            .await
            .map_err(map_error)?;
        let self_user = self.self_user.clone();
        let self_bot = self.self_bot.clone();
        let mut out = Vec::with_capacity(response.messages.len());
        let mut missing_users = Vec::new();
        for message in &response.messages {
            let (unified, inline_avatar) =
                match history_message(room, message, self_user.as_deref(), self_bot.as_deref()) {
                    Some(pair) => pair,
                    None => continue,
                };
            if let Some(avatar) = inline_avatar {
                self.record_user_avatar(avatar, Some(room));
            } else if let Some(sender_id) = unified.sender_id()
                && !self.known_users.contains(sender_id.as_str())
                && !missing_users
                    .iter()
                    .any(|id: &String| id == sender_id.as_str())
                && missing_users.len() < 8
            {
                missing_users.push(sender_id.as_str().to_owned());
            }
            out.push(unified);
        }
        for user_id in missing_users {
            self.fetch_user_avatar(&user_id, Some(room)).await;
        }
        Ok(out)
    }

    async fn send_text(
        &mut self,
        room: &RoomId,
        text: &str,
        reply_to: Option<&MessageId>,
    ) -> Result<UnifiedMessage, SlackError> {
        let session = self.client.open_session(&self.token);
        let mut request = SlackApiChatPostMessageRequest::new(
            SlackChannelId(room.as_str().to_owned()),
            SlackMessageContent::new().with_text(text.to_owned()),
        );
        // T-29: a reply threads under the replied-to message (Slack's
        // thread root ts); without one the send is a plain channel post.
        if let Some(reply) = reply_to {
            request.thread_ts = Some(SlackTs(reply.as_str().to_owned()));
        }
        let response = session
            .chat_post_message(&request)
            .await
            .map_err(map_error)?;
        let timestamp = response.ts.0.clone();
        let mut message = UnifiedMessage::new(
            Platform::Slack,
            room.clone(),
            MessageId::new(timestamp.clone()),
            slack_ts_millis(&timestamp),
            true,
            MessageContent::Text(text.to_owned()),
        );
        message.advance_status(MessageStatus::Sent);
        Ok(message)
    }

    /// T-29: upload one file and post it as a Slack file message. The ack
    /// carries the local path so a Failed file row can retry. Item 8: Slack
    /// deprecated `files.upload`, so the send is the external upload flow —
    /// `files.getUploadURLExternal`, upload the bytes to the returned URL,
    /// then `files.completeUploadExternal` sharing the file to the room. Any
    /// step failing fails the whole send; a retry reruns all three steps.
    async fn send_file(&mut self, room: &RoomId, path: &Path) -> Result<UnifiedMessage, SlackError> {
        let bytes = std::fs::read(path).map_err(|error| SlackError::Retryable {
            detail: error.to_string(),
        })?;
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| String::from("file"));
        let size = bytes.len() as u64;
        let session = self.client.open_session(&self.token);
        let url_request =
            SlackApiFilesGetUploadUrlExternalRequest::new(name.clone(), bytes.len());
        let prepared = session
            .get_upload_url_external(&url_request)
            .await
            .map_err(map_error)?;
        let file_id = prepared.file_id;
        let upload_request = SlackApiFilesUploadViaUrlRequest::new(
            prepared.upload_url,
            bytes,
            String::from("application/octet-stream"),
        );
        session
            .files_upload_via_url(&upload_request)
            .await
            .map_err(map_error)?;
        let complete_request =
            SlackApiFilesCompleteUploadExternalRequest::new(vec![SlackApiFilesComplete::new(
                file_id.clone(),
            )])
            .with_channel_id(SlackChannelId(room.as_str().to_owned()));
        session
            .files_complete_upload_external(&complete_request)
            .await
            .map_err(map_error)?;
        let mut message = UnifiedMessage::new(
            Platform::Slack,
            room.clone(),
            MessageId::new(file_id.0.clone()),
            now_millis(),
            true,
            MessageContent::File {
                name,
                size,
                path: Some(path.to_string_lossy().into_owned()),
            },
        );
        message.advance_status(MessageStatus::Sent);
        Ok(message)
    }

    async fn next_message(&mut self) -> Result<Option<SlackInbound>, SlackError> {
        match self.incoming.recv().await {
            Some(TransportSignal::Message { message, avatar }) => {
                let room_id = message.room_id().clone();
                if let Some(avatar) = avatar {
                    self.record_user_avatar(avatar, Some(&room_id));
                } else if let Some(sender_id) = message.sender_id().cloned() {
                    self.fetch_user_avatar(sender_id.as_str(), Some(&room_id))
                        .await;
                }
                Ok(Some(SlackInbound::Message(message)))
            }
            // Item 9: a remote reaction change passes through untouched.
            Some(TransportSignal::Reaction {
                room,
                message_id,
                emoji,
                present,
            }) => Ok(Some(SlackInbound::Reaction {
                room,
                message_id,
                emoji,
                present,
            })),
            Some(TransportSignal::Failed(error)) => Err(error),
            None => Ok(None),
        }
    }

    /// Item 9: reactions.add / reactions.remove against the message's channel
    /// and ts (Slack keys a reaction by channel + message timestamp).
    async fn set_reaction(
        &mut self,
        room: &RoomId,
        message_id: &MessageId,
        emoji: &str,
        present: bool,
    ) -> Result<(), SlackError> {
        let session = self.client.open_session(&self.token);
        let channel = SlackChannelId(room.as_str().to_owned());
        let name = SlackReactionName(emoji.to_owned());
        let timestamp = SlackTs(message_id.as_str().to_owned());
        if present {
            session
                .reactions_add(
                    &SlackApiReactionsAddRequest::new(channel, name, timestamp),
                )
                .await
                .map_err(map_error)?;
        } else {
            session
                .reactions_remove(&SlackApiReactionsRemoveRequest::new(name).with_channel(channel).with_timestamp(timestamp))
                .await
                .map_err(map_error)?;
        }
        Ok(())
    }

    async fn take_avatars(&mut self) -> Vec<AvatarRef> {
        std::mem::take(&mut self.pending_avatars)
    }
}

fn map_error(error: SlackClientError) -> SlackError {
    let kind = match &error {
        SlackClientError::RateLimitError(_) => SlackErrorKind::RateLimit,
        SlackClientError::ApiError(api) if fatal_code(&api.code) => SlackErrorKind::AuthFatal,
        _ => SlackErrorKind::Transport,
    };
    match slack_error_class(kind) {
        SlackErrorClass::Fatal => SlackError::Fatal {
            detail: error.to_string(),
        },
        SlackErrorClass::RetryAfter => {
            let retry_after = match &error {
                SlackClientError::RateLimitError(rate) => rate
                    .retry_after
                    .map(|delay| u32::try_from(delay.as_secs()).unwrap_or(u32::MAX))
                    .unwrap_or(0),
                _ => 0,
            };
            SlackError::RateLimited { retry_after }
        }
        SlackErrorClass::Retryable => SlackError::Retryable {
            detail: error.to_string(),
        },
    }
}

/// Slack codes that mean the token itself is bad. These never enter a retry
/// loop; the user must supply a new token.
fn fatal_code(code: &str) -> bool {
    matches!(
        code,
        "invalid_auth" | "token_revoked" | "account_inactive" | "not_authed"
    )
}

/// Classify a Socket Mode error from the concrete type slack-morphism hands
/// the handler, never from the message string. A `SlackClientProtocolError`
/// (or a wrapped `SlackClientError::ProtocolError`) is a frame that did not
/// deserialize; everything else is a real socket/transport failure.
pub fn classify_socket_error(
    error: &(dyn std::error::Error + Send + Sync + 'static),
) -> SlackSocketError {
    match protocol_error(error) {
        Some(_) => SlackSocketError::Parse,
        None => SlackSocketError::Transport,
    }
}

fn protocol_error<'a>(
    error: &'a (dyn std::error::Error + Send + Sync + 'static),
) -> Option<&'a SlackClientProtocolError> {
    if let Some(protocol) = error.downcast_ref::<SlackClientProtocolError>() {
        return Some(protocol);
    }
    match error.downcast_ref::<SlackClientError>() {
        Some(SlackClientError::ProtocolError(protocol)) => Some(protocol),
        _ => None,
    }
}

fn socket_error(
    error: Box<dyn std::error::Error + Send + Sync>,
    _client: Arc<SlackHyperClient>,
    states: SlackClientEventsUserState,
) -> HttpStatusCode {
    match slack_socket_error_class(classify_socket_error(error.as_ref())) {
        // An unknown/unparseable event is harmless: count it, log once per
        // type, and never touch auth state or the reconnect path.
        SlackSocketAction::Ignore => {
            let event_type = ignored_event_type(error.as_ref());
            if let Ok(guard) = states.try_read()
                && let Some(context) = guard.get_user_state::<SocketContext>()
            {
                context.ignored.note(&event_type);
            }
        }
        SlackSocketAction::Reconnect => {
            eprintln!("chatmux: slack socket error: {error}");
            let signal = TransportSignal::Failed(SlackError::Retryable {
                detail: format!("socket: {error}"),
            });
            if let Ok(guard) = states.try_read()
                && let Some(context) = guard.get_user_state::<SocketContext>()
                && context.signals.try_send(signal).is_err()
            {
                note_drop(&context.dropped, "socket error");
            }
        }
    }
    HttpStatusCode::OK
}

/// The `type` field of the frame that failed to parse, for the once-per-type
/// log. Falls back to `unparseable` when the body itself is not JSON.
fn ignored_event_type(error: &(dyn std::error::Error + Send + Sync + 'static)) -> String {
    protocol_error(error)
        .and_then(|protocol| protocol.json_body.as_deref())
        .and_then(|body| serde_json::from_str::<serde_json::Value>(body).ok())
        .and_then(|value| {
            value
                .get("type")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| String::from("unparseable"))
}

async fn push_event(
    event: SlackPushEventCallback,
    _client: Arc<SlackHyperClient>,
    states: SlackClientEventsUserState,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let context = {
        let guard = states.read().await;
        guard.get_user_state::<SocketContext>().cloned()
    };
    let Some(context) = context else {
        return Ok(());
    };
    if let Some((message, avatar)) = event_message(
        &event.event,
        context.self_user.as_deref(),
        context.self_bot.as_deref(),
    ) {
        // Never await / block the ACK path. A full queue drops the event; the
        // L2 upsert makes Slack's redelivery harmless.
        if context
            .signals
            .try_send(TransportSignal::Message { message, avatar })
            .is_err()
        {
            note_drop(&context.dropped, "event");
        }
        return Ok(());
    }
    // Item 9: reaction_added / reaction_removed carry the target message's
    // channel + ts; a file reaction carries no message and is skipped.
    if let Some(signal) = reaction_signal(&event.event)
        && context.signals.try_send(signal).is_err()
    {
        note_drop(&context.dropped, "reaction");
    }
    Ok(())
}

/// Item 9: one Socket Mode reaction event as a transport signal. `None` when
/// the event is not a reaction or its item is not a message.
fn reaction_signal(body: &SlackEventCallbackBody) -> Option<TransportSignal> {
    let (name, item, present) = match body {
        SlackEventCallbackBody::ReactionAdded(event) => (&event.reaction, &event.item, true),
        SlackEventCallbackBody::ReactionRemoved(event) => (&event.reaction, &event.item, false),
        _ => return None,
    };
    let SlackReactionsItem::Message(message) = item else {
        return None;
    };
    let channel = message.origin.channel.as_ref()?;
    Some(TransportSignal::Reaction {
        room: RoomId::new(channel.0.clone()),
        message_id: MessageId::new(message.origin.ts.0.clone()),
        emoji: name.0.clone(),
        present,
    })
}

fn note_drop(dropped: &AtomicU64, what: &str) {
    let total = dropped.fetch_add(1, Ordering::Relaxed).saturating_add(1);
    eprintln!("chatmux: slack {what} dropped (queue full, total {total})");
}

/// Copies a partner's avatar onto a 1:1 DM `room_id`, returning `None` if the
/// avatar belongs to `self_user` so an own message never overwrites the partner.
pub fn dm_partner_avatar(
    self_user: Option<&str>,
    dm_room: &RoomId,
    avatar: &AvatarRef,
) -> Option<AvatarRef> {
    if self_user.is_some_and(|me| me == avatar.owner.as_str()) {
        return None;
    }
    let mut dm_avatar = avatar.clone();
    dm_avatar.owner = dm_room.clone();
    Some(dm_avatar)
}

fn inline_sender_avatar(
    sender: &SlackMessageSender,
    sender_user: Option<&str>,
    is_from_me: bool,
) -> Option<AvatarRef> {
    if is_from_me {
        return None;
    }
    let user_id = sender_user?;
    sender
        .user_profile
        .as_ref()
        .and_then(|profile| media::user_profile_avatar(user_id, profile))
}

/// Item 9: the reaction names a Slack message payload carries (`content.reactions`).
fn reaction_names(content: &SlackMessageContent) -> Vec<String> {
    content
        .reactions
        .as_ref()
        .map(|reactions| {
            reactions
                .iter()
                .map(|reaction| reaction.name.0.clone())
                .collect()
        })
        .unwrap_or_default()
}

pub fn event_message(
    body: &SlackEventCallbackBody,
    self_user: Option<&str>,
    self_bot: Option<&str>,
) -> Option<(UnifiedMessage, Option<AvatarRef>)> {
    let SlackEventCallbackBody::Message(event) = body else {
        return None;
    };
    let channel = event.origin.channel.as_ref()?;
    let timestamp = event.origin.ts.0.clone();
    let text = event
        .content
        .as_ref()
        .and_then(|content| content.text.clone())
        .unwrap_or_default();
    let files = event.content.as_ref().and_then(|content| content.files.as_deref());
    let sender_user = event.sender.user.as_ref().map(|user| user.0.as_str());
    let is_from_me = sender_is_me(
        sender_user,
        event.sender.bot_id.as_ref().map(|bot| bot.0.as_str()),
        self_user,
        self_bot,
    );
    let room = RoomId::new(channel.0.clone());
    let id = MessageId::new(timestamp.clone());
    let mut unified = UnifiedMessage::new(
        Platform::Slack,
        room.clone(),
        id.clone(),
        slack_ts_millis(&timestamp),
        is_from_me,
        text_content(text),
    );
    if !is_from_me && let Some(user_id) = sender_user {
        unified.set_sender_id(Some(RoomId::new(user_id.to_owned())));
    }
    unified.set_media(media::media_ref(Platform::Slack, &room, &id, files));
    if let Some(content) = event.content.as_ref() {
        unified.set_reactions(reaction_names(content));
    }
    let inline_avatar = inline_sender_avatar(&event.sender, sender_user, is_from_me);
    Some((unified, inline_avatar))
}

pub fn history_message(
    room: &RoomId,
    message: &SlackHistoryMessage,
    self_user: Option<&str>,
    self_bot: Option<&str>,
) -> Option<(UnifiedMessage, Option<AvatarRef>)> {
    let timestamp = message.origin.ts.0.clone();
    let text = message.content.text.clone().unwrap_or_default();
    let files = message.content.files.as_deref();
    let sender_user = message.sender.user.as_ref().map(|user| user.0.as_str());
    let is_from_me = sender_is_me(
        sender_user,
        message.sender.bot_id.as_ref().map(|bot| bot.0.as_str()),
        self_user,
        self_bot,
    );
    let id = MessageId::new(timestamp.clone());
    let mut unified = UnifiedMessage::new(
        Platform::Slack,
        room.clone(),
        id.clone(),
        slack_ts_millis(&timestamp),
        is_from_me,
        text_content(text),
    );
    if !is_from_me && let Some(user_id) = sender_user {
        unified.set_sender_id(Some(RoomId::new(user_id.to_owned())));
    }
    unified.set_media(media::media_ref(Platform::Slack, room, &id, files));
    unified.set_reactions(reaction_names(&message.content));
    let inline_avatar = inline_sender_avatar(&message.sender, sender_user, is_from_me);
    Some((unified, inline_avatar))
}

fn sender_is_me(
    sender_user: Option<&str>,
    sender_bot: Option<&str>,
    self_user: Option<&str>,
    self_bot: Option<&str>,
) -> bool {
    sender_user.is_some_and(|user| Some(user) == self_user)
        || sender_bot.is_some_and(|bot| Some(bot) == self_bot)
}

fn text_content(text: String) -> MessageContent {
    if text.is_empty() {
        MessageContent::Unsupported
    } else {
        MessageContent::Text(text)
    }
}

/// Slack `ts` is `"seconds.fraction"`. Produce milliseconds without indexing or
/// floats so an odd payload degrades to an epoch value instead of panicking.
fn slack_ts_millis(ts: &str) -> i64 {
    let (seconds, fraction) = ts.split_once('.').unwrap_or((ts, "0"));
    let seconds = seconds.parse::<i64>().unwrap_or(0);
    let digits: String = fraction.chars().take(3).collect();
    let millis = match digits.len() {
        0 => 0,
        1 => digits.parse::<i64>().unwrap_or(0).saturating_mul(100),
        2 => digits.parse::<i64>().unwrap_or(0).saturating_mul(10),
        _ => digits.parse::<i64>().unwrap_or(0),
    };
    seconds.saturating_mul(1_000).saturating_add(millis)
}

/// Wall-clock milliseconds for the file-send ack timestamp (T-29). The
/// external upload responses carry no ts this path uses, so the ack lands at
/// send time.
fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
}
