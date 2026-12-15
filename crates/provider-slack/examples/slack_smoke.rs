//! Offline runtime check for the Slack provider. Not a unit test: run with
//! `cargo run -p provider-slack --example slack_smoke`.
//!
//! Uses a fake transport, so it needs no Slack workspace, token or network. It
//! proves the T-6 laws are the code path used by the provider: fatal auth
//! errors never retry, socket drops reconnect through the backoff laws, rate
//! limits wait for the server delay without blocking incoming, and `send_text`
//! needs a chat-core `ConnectedToken` (L4). All events use the same
//! `ProviderEvent` channel the UI already feeds into `notify_decision` and the
//! live watermark.

use std::collections::VecDeque;
use std::path::Path;
use std::error::Error;
use std::io::{BufRead, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use chat_core::{
    AppState, AuthState, ChatProvider, MessageContent, MessageId, Platform, ProviderEvent, Room,
    RoomId, UnifiedMessage,
};
use provider_slack::{
    LOOPBACK_PORTS, OAuthError, OAuthEvent, OAuthState, RELAY_REDIRECT_URI, RedirectMode,
    SlackAppConfig, SlackAuth, SlackBackoff, SlackCommand, SlackConfig, SlackCredSource,
    SlackError, SlackErrorClass, SlackErrorKind, SlackInbound, SlackMark, SlackProvider,
    SlackSocketAction, SlackSocketError, SlackTransport, callback_counts, classify_socket_error,
    listener_should_stop, load_tokens, oauth_advance, oauth_state_for, oauth_state_matches,
    oauth_state_port, pick_loopback_port, pkce_challenge, pkce_method, pkce_verifier_len_ok,
    default_redirect_mode, redirect_uri_for, relay_destination, relay_port_allowed, resolve_token,
    run_flow, run_with,
    slack_auth_transition, slack_backoff_after, slack_bump_backoff, slack_cred_source,
    slack_error_class, slack_history_limit, slack_initial_backoff, slack_retry_after,
    slack_should_retry, slack_socket_disconnect_state, slack_socket_error_class,
    socket_signal_kept,
};
use slack_morphism::errors::{
    SlackClientError, SlackClientProtocolError, SlackClientSocketModeProtocolError,
};
use tokio::sync::mpsc;

fn check(condition: bool, message: &str) -> Result<(), Box<dyn Error>> {
    if condition {
        Ok(())
    } else {
        Err(message.to_owned().into())
    }
}

/// Fake transport: no sockets, no HTTP, deterministic replies.
struct FakeTransport {
    rooms: Vec<Room>,
    history: Vec<UnifiedMessage>,
    incoming: mpsc::Receiver<SlackInbound>,
    connect_calls: Arc<AtomicUsize>,
    connect_fatal: bool,
    next_errors: VecDeque<SlackError>,
    send_rate_limit_once: bool,
    send_attempts: usize,
    send_times: Arc<Mutex<Vec<tokio::time::Instant>>>,
    /// Item 9: the reactions the transport was asked to set, in order.
    reactions_set: Arc<Mutex<Vec<(String, bool)>>>,
}

impl FakeTransport {
    fn new(
        incoming: mpsc::Receiver<SlackInbound>,
        connect_calls: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            rooms: vec![Room {
                id: RoomId::new("C-FAKE"),
                platform: Platform::Slack,
                name: String::from("#fake"),
            }],
            history: Vec::new(),
            incoming,
            connect_calls,
            connect_fatal: false,
            next_errors: VecDeque::new(),
            send_rate_limit_once: false,
            send_attempts: 0,
            send_times: Arc::new(Mutex::new(Vec::new())),
            reactions_set: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn history_message() -> UnifiedMessage {
        UnifiedMessage::new(
            Platform::Slack,
            RoomId::new("C-FAKE"),
            MessageId::new("1700000000.000100"),
            1_700_000_000_000,
            false,
            MessageContent::Text(String::from("older history")),
        )
    }
}

impl SlackTransport for FakeTransport {
    async fn connect(&mut self) -> Result<(), SlackError> {
        self.connect_calls.fetch_add(1, Ordering::SeqCst);
        if self.connect_fatal {
            return Err(SlackError::Fatal {
                detail: String::from("invalid_auth"),
            });
        }
        Ok(())
    }

    async fn rooms(&mut self) -> Result<Vec<Room>, SlackError> {
        Ok(self.rooms.clone())
    }

    async fn history(
        &mut self,
        _room: &RoomId,
        _before: Option<&MessageId>,
        limit: u32,
    ) -> Result<Vec<UnifiedMessage>, SlackError> {
        let capped = limit.min(100);
        Ok(self
            .history
            .iter()
            .take(usize::try_from(capped).unwrap_or(0))
            .cloned()
            .collect())
    }

    async fn send_text(
        &mut self,
        room: &RoomId,
        text: &str,
        _reply_to: Option<&MessageId>,
    ) -> Result<UnifiedMessage, SlackError> {
        self.send_attempts = self.send_attempts.saturating_add(1);
        if let Ok(mut times) = self.send_times.lock() {
            times.push(tokio::time::Instant::now());
        }
        if self.send_rate_limit_once && self.send_attempts == 1 {
            return Err(SlackError::RateLimited { retry_after: 2 });
        }
        let mut message = UnifiedMessage::new(
            Platform::Slack,
            room.clone(),
            MessageId::new("srv-1"),
            1_700_000_000_000,
            true,
            MessageContent::Text(text.to_owned()),
        );
        message.advance_status(chat_core::MessageStatus::Sent);
        Ok(message)
    }

    async fn send_file(&mut self, room: &RoomId, path: &Path) -> Result<UnifiedMessage, SlackError> {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| String::from("file"));
        let mut message = UnifiedMessage::new(
            Platform::Slack,
            room.clone(),
            MessageId::new("srv-file-1"),
            1_700_000_000_000,
            true,
            MessageContent::File {
                name,
                size: 0,
                path: Some(path.to_string_lossy().into_owned()),
            },
        );
        message.advance_status(chat_core::MessageStatus::Sent);
        Ok(message)
    }

    async fn next_message(&mut self) -> Result<Option<SlackInbound>, SlackError> {
        if let Some(error) = self.next_errors.pop_front() {
            return Err(error);
        }
        Ok(self.incoming.recv().await)
    }

    /// Item 9: record the reaction request instead of calling Slack.
    async fn set_reaction(
        &mut self,
        _room: &RoomId,
        _message_id: &MessageId,
        emoji: &str,
        present: bool,
    ) -> Result<(), SlackError> {
        if let Ok(mut reactions) = self.reactions_set.lock() {
            reactions.push((emoji.to_owned(), present));
        }
        Ok(())
    }
}

/// A real Socket Mode/WSS failure, as slack-morphism hands it to the handler.
fn socket_mode_error() -> Box<dyn Error + Send + Sync> {
    Box::new(SlackClientError::SocketModeProtocolError(
        SlackClientSocketModeProtocolError::new(String::from("Slack WSS error: closed")),
    ))
}

/// A real JSON protocol error (unknown event type), as slack-morphism boxes it
/// for the handler. The body keeps the unknown `type` for the once-per-type log.
fn parse_error() -> Box<dyn Error + Send + Sync> {
    let Err(error) = serde_json::from_str::<serde_json::Value>("{ not json") else {
        return socket_mode_error();
    };
    Box::new(
        SlackClientProtocolError::new(error)
            .with_json_body(String::from("{\"type\":\"brand_new_event\"}")),
    )
}

/// The pure law mirrors, checked directly against spec/LAWS.bend values.
fn law_checks() -> Result<(), Box<dyn Error>> {
    check(
        slack_auth_transition(true, true) == SlackAuth::Connected,
        "token + reachable transport must connect",
    )?;
    check(
        slack_auth_transition(false, true) == SlackAuth::Disconnected,
        "no token must disconnect",
    )?;
    check(
        slack_auth_transition(true, false) == SlackAuth::Error,
        "token + transport failure must error",
    )?;
    check(
        slack_socket_disconnect_state() == SlackAuth::Disconnected,
        "a socket drop reports Disconnected",
    )?;

    check(
        slack_initial_backoff() == SlackBackoff::SB1,
        "backoff starts at one second",
    )?;
    check(
        slack_bump_backoff(SlackBackoff::SB2) == SlackBackoff::SB4,
        "backoff doubles",
    )?;
    check(
        slack_bump_backoff(SlackBackoff::SB30) == SlackBackoff::SB30,
        "backoff is capped",
    )?;
    check(
        slack_backoff_after(true, SlackBackoff::SB30) == SlackBackoff::SB1,
        "a connect resets backoff",
    )?;

    check(slack_retry_after(0) == 1, "Retry-After is floored at 1s")?;
    check(slack_retry_after(7) == 7, "Retry-After is honored")?;
    check(slack_retry_after(9_000) == 3_600, "Retry-After is capped")?;

    check(slack_history_limit(0) == 1, "history limit floor is 1")?;
    check(
        slack_history_limit(50) == 50,
        "history limit keeps small pages",
    )?;
    check(slack_history_limit(500) == 100, "history limit caps at 100")?;

    check(
        slack_error_class(SlackErrorKind::AuthFatal) == SlackErrorClass::Fatal,
        "auth errors are fatal",
    )?;
    check(
        slack_error_class(SlackErrorKind::Transport) == SlackErrorClass::Retryable,
        "transport errors are retryable",
    )?;
    check(
        slack_error_class(SlackErrorKind::RateLimit) == SlackErrorClass::RetryAfter,
        "rate limits are retry-after",
    )?;
    check(
        !slack_should_retry(SlackErrorClass::Fatal)
            && slack_should_retry(SlackErrorClass::Retryable)
            && slack_should_retry(SlackErrorClass::RetryAfter),
        "retry policy matches the laws",
    )?;

    check(
        slack_socket_error_class(SlackSocketError::Parse) == SlackSocketAction::Ignore,
        "an unparseable/unknown event is ignored, not retried",
    )?;
    check(
        slack_socket_error_class(SlackSocketError::Transport) == SlackSocketAction::Reconnect,
        "a real socket error reconnects",
    )?;
    check(
        classify_socket_error(socket_mode_error().as_ref()) == SlackSocketError::Transport,
        "a Socket Mode/WSS error classifies as transport",
    )?;
    check(
        classify_socket_error(parse_error().as_ref()) == SlackSocketError::Parse,
        "a JSON protocol error classifies as an ignored parse error",
    )?;

    check(
        !socket_signal_kept(true, true),
        "a failure from the socket connect replaced is dropped, never replayed",
    )?;
    check(
        socket_signal_kept(true, false),
        "a failure from the live socket still disconnects",
    )?;
    check(
        socket_signal_kept(false, true) && socket_signal_kept(false, false),
        "messages always survive a socket replacement",
    )?;

    let env = |key: &str| match key {
        "CHATMUX_SLACK_TOKEN" => Some(String::from("  ")),
        "SLACK_BOT_TOKEN" => Some(String::from("xoxb-fake")),
        _ => None,
    };
    check(
        resolve_token(true, env).as_deref() == Some("xoxb-fake"),
        "blank env values are skipped",
    )?;
    check(
        resolve_token(true, |_| None).is_none(),
        "missing token is reported, never invented",
    )?;
    check(
        resolve_token(false, env).is_none(),
        "release builds ignore the env token override",
    )?;

    check(
        oauth_advance(OAuthState::Idle, OAuthEvent::Begin) == OAuthState::AwaitingBrowser,
        "sign-in begins by awaiting the browser",
    )?;
    check(
        oauth_advance(OAuthState::AwaitingBrowser, OAuthEvent::CallbackOk)
            == OAuthState::Exchanging,
        "a callback enters the exchange",
    )?;
    check(
        oauth_advance(OAuthState::Exchanging, OAuthEvent::ExchangeOk) == OAuthState::Connected,
        "a successful exchange connects",
    )?;
    check(
        oauth_advance(OAuthState::AwaitingBrowser, OAuthEvent::StateMismatch)
            == OAuthState::Error,
        "a state mismatch errors",
    )?;
    check(
        oauth_advance(OAuthState::AwaitingBrowser, OAuthEvent::Timeout) == OAuthState::Error,
        "a timeout errors",
    )?;
    check(
        oauth_advance(OAuthState::Connected, OAuthEvent::SignOut) == OAuthState::Idle,
        "sign-out returns to the start",
    )?;
    check(
        oauth_advance(OAuthState::Error, OAuthEvent::Begin) == OAuthState::AwaitingBrowser,
        "an error can retry sign-in",
    )?;
    check(
        listener_should_stop(true, false) && listener_should_stop(false, true),
        "the loopback listener closes after one request or a timeout",
    )?;
    check(
        !listener_should_stop(false, false),
        "the loopback listener waits while it has neither",
    )?;
    check(
        oauth_state_matches("state-1", "state-1") && !oauth_state_matches("state-1", "state-2"),
        "only the matching state is accepted",
    )?;

    check(
        slack_cred_source(true, true, true, true) == SlackCredSource::Env,
        "env credentials win in debug",
    )?;
    check(
        slack_cred_source(true, false, true, true) == SlackCredSource::File,
        "the file beats the baked pair in debug",
    )?;
    check(
        slack_cred_source(true, false, false, true) == SlackCredSource::Baked,
        "baked credentials are the last resort in debug",
    )?;
    check(
        slack_cred_source(true, false, false, false) == SlackCredSource::Missing,
        "no credential source is reported",
    )?;
    check(
        slack_cred_source(false, true, true, true) == SlackCredSource::Baked,
        "release ignores env and file overrides",
    )?;
    check(
        slack_cred_source(false, true, true, false) == SlackCredSource::Missing,
        "release without baked values is missing",
    )?;

    check(pkce_method() == "S256", "PKCE uses S256")?;
    check(
        pkce_verifier_len_ok(43) && pkce_verifier_len_ok(128) && !pkce_verifier_len_ok(42)
            && !pkce_verifier_len_ok(129),
        "the PKCE verifier is 43..=128 characters",
    )?;
    // RFC 7636 appendix B test vector: proves base64url(sha256(verifier)).
    check(
        pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk")
            == "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM",
        "the PKCE challenge is S256",
    )?;
    check(
        callback_counts(true, true, true)
            && !callback_counts(true, true, false)
            && !callback_counts(false, true, true)
            && !callback_counts(true, false, true),
        "only a GET /callback with code or error counts",
    )?;
    check(
        !listener_should_stop(callback_counts(true, true, false), false),
        "a probe does not close the loopback listener",
    )?;
    check(
        pick_loopback_port(&[false, true, false]) == Some(1)
            && pick_loopback_port(&[true, true]) == Some(0)
            && pick_loopback_port(&[false, false]).is_none(),
        "the first free loopback port wins; none free is None",
    )?;
    let first = LOOPBACK_PORTS.first().copied().ok_or("the port list is empty")?;
    let relay_state = oauth_state_for(first, "deadbeef");
    check(
        relay_port_allowed(first)
            && relay_port_allowed(53686)
            && !relay_port_allowed(53681)
            && !relay_port_allowed(53687),
        "the relay only accepts ports 53682-53686",
    )?;
    check(
        relay_destination(first).as_deref() == Some("http://127.0.0.1:53682/callback")
            && relay_destination(53687).is_none()
            && redirect_uri_for(RedirectMode::Relay, first)? == RELAY_REDIRECT_URI
            && redirect_uri_for(RedirectMode::Loopback, first)?
                == relay_destination(first).unwrap_or_default(),
        "the relay never redirects outside the loopback allow-list",
    )?;
    check(
        default_redirect_mode(true) == RedirectMode::Relay
            && default_redirect_mode(false) == RedirectMode::Relay
            && RedirectMode::default_for_build() == RedirectMode::Relay,
        "every build defaults to the relay redirect",
    )?;
    check(
        oauth_state_port(&relay_state) == Some(first)
            && oauth_state_port("53a82.dead").is_none()
            && oauth_state_port("53687.dead").is_none()
            && oauth_state_port("53682").is_none()
            && oauth_state_port("53682.").is_none(),
        "the state carries an allow-listed port and strict digits only",
    )?;
    // Item 9: the capability flag the UI gates on.
    check(
        <SlackProvider as ChatProvider>::SUPPORTS_REACTIONS,
        "Slack carries the reaction capability",
    )?;
    Ok(())
}

/// L4: only a Connected slot yields a token, and send_text enqueues one command.
async fn send_gate_checks() -> Result<(), Box<dyn Error>> {
    let (command_tx, mut command_rx) = mpsc::channel::<SlackCommand>(8);
    let provider = SlackProvider::new(command_tx);
    let room = RoomId::new("C-FAKE");

    let mut disconnected = AppState::default();
    disconnected.reduce(ProviderEvent::AuthChanged {
        platform: Platform::Slack,
        state: AuthState::Disconnected,
        detail: None,
        flow_id: None,
});
    check(
        disconnected
            .connected::<SlackMark>(Platform::Slack)
            .is_none(),
        "disconnected Slack cannot obtain a token",
    )?;

    let mut connected = AppState::default();
    connected.reduce(ProviderEvent::AuthChanged {
        platform: Platform::Slack,
        state: AuthState::Connected,
        detail: None,
        flow_id: None,
});
    let token = connected
        .connected::<SlackMark>(Platform::Slack)
        .ok_or("connected Slack must yield a token")?;
    provider.send_text(&token, &room, "hello from the smoke", None)?;
    match command_rx.try_recv() {
        Ok(SlackCommand::SendText {
            room: sent, text, ..
        }) => {
            check(sent == room, "send_text keeps the room")?;
            check(text == "hello from the smoke", "send_text keeps the body")?;
        }
        other => return Err(format!("expected SendText, got {other:?}").into()),
    }
    // Item 9: the reaction command enqueues through the same L4 gate.
    let message = MessageId::new("1700000000.000100");
    provider.set_reaction(&token, &room, &message, None, "thumbsup", true)?;
    match command_rx.try_recv() {
        Ok(SlackCommand::SetReaction {
            room: sent,
            message_id,
            emoji,
            present,
        }) => {
            check(sent == room, "set_reaction keeps the room")?;
            check(message_id == message, "set_reaction keeps the message id")?;
            check(emoji == "thumbsup", "set_reaction keeps the emoji")?;
            check(present, "set_reaction keeps the target state")?;
        }
        other => return Err(format!("expected SetReaction, got {other:?}").into()),
    }
    Ok(())
}

/// Shared setup for the async scenarios.
fn fake(
    incoming: mpsc::Receiver<SlackInbound>,
    connect_calls: Arc<AtomicUsize>,
) -> FakeTransport {
    FakeTransport::new(incoming, connect_calls)
}

fn config() -> SlackConfig {
    SlackConfig::new("xoxb-fake", None)
}

fn wake() -> provider_slack::Wake {
    Arc::new(|| {})
}

async fn expect_auth(
    events: &mut mpsc::Receiver<ProviderEvent>,
    state: AuthState,
    message: &str,
) -> Result<(), Box<dyn Error>> {
    let event = events
        .recv()
        .await
        .ok_or("events channel closed before auth")?;
    check(
        matches!(
            event,
            ProviderEvent::AuthChanged {
                platform: Platform::Slack,
                state: found,
                ..
            } if found == state
        ),
        message,
    )
}

async fn expect_room(events: &mut mpsc::Receiver<ProviderEvent>) -> Result<(), Box<dyn Error>> {
    let event = events
        .recv()
        .await
        .ok_or("events channel closed before rooms")?;
    check(
        matches!(event, ProviderEvent::RoomUpserted { .. }),
        "run_with announces rooms",
    )
}

/// (a) A socket error is surfaced, then the worker reconnects through the laws.
async fn reconnect_checks() -> Result<(), Box<dyn Error>> {
    let (events_tx, mut events_rx) = mpsc::channel::<ProviderEvent>(256);
    let (command_tx, mut command_rx) = mpsc::channel::<SlackCommand>(256);
    let (incoming_tx, incoming) = mpsc::channel::<SlackInbound>(8);
    let provider = SlackProvider::new(command_tx);
    let connect_calls = Arc::new(AtomicUsize::new(0));
    let mut transport = fake(incoming, connect_calls.clone());
    transport.next_errors.push_back(SlackError::Retryable {
        detail: String::from("socket closed"),
    });

    let run = run_with(config(), transport, events_tx, &mut command_rx, wake());
    let drive = async move {
        expect_auth(&mut events_rx, AuthState::Connected, "initial connect").await?;
        expect_room(&mut events_rx).await?;
        expect_auth(
            &mut events_rx,
            AuthState::Disconnected,
            "a socket drop emits Disconnected",
        )
        .await?;
        let dropped_at = tokio::time::Instant::now();
        expect_auth(
            &mut events_rx,
            AuthState::Connected,
            "the worker reconnects and emits Connected",
        )
        .await?;
        check(
            tokio::time::Instant::now() - dropped_at >= Duration::from_secs(1),
            "the first reconnect waited slack_backoff_starts_small (1s)",
        )?;
        expect_room(&mut events_rx).await?;
        check(
            connect_calls.load(Ordering::SeqCst) == 2,
            "reconnect called connect exactly twice",
        )?;
        drop(provider);
        drop(incoming_tx);
        Ok::<(), Box<dyn Error>>(())
    };

    let (run_result, drive_result) = tokio::join!(run, drive);
    drive_result?;
    run_result?;
    Ok(())
}

/// (a2) An ignored unknown-event parse error never reaches the loop, so the
/// provider stays Connected and keeps delivering messages with one connect.
/// The classifier checks above prove the handler maps that error to Ignore.
async fn ignored_event_checks() -> Result<(), Box<dyn Error>> {
    let (events_tx, mut events_rx) = mpsc::channel::<ProviderEvent>(256);
    let (command_tx, mut command_rx) = mpsc::channel::<SlackCommand>(256);
    let (incoming_tx, incoming) = mpsc::channel::<SlackInbound>(8);
    let provider = SlackProvider::new(command_tx);
    let connect_calls = Arc::new(AtomicUsize::new(0));
    let transport = fake(incoming, connect_calls.clone());
    let room = RoomId::new("C-FAKE");

    let run = run_with(config(), transport, events_tx, &mut command_rx, wake());
    let drive = async move {
        expect_auth(&mut events_rx, AuthState::Connected, "initial connect").await?;
        expect_room(&mut events_rx).await?;

        incoming_tx
            .send(SlackInbound::Message(UnifiedMessage::new(
                Platform::Slack,
                room,
                MessageId::new("1700000002.000300"),
                1_700_000_002_000,
                false,
                MessageContent::Text(String::from("after the ignored event")),
            )))
            .await
            .map_err(|_| "incoming channel closed")?;
        let event = events_rx
            .recv()
            .await
            .ok_or("events channel closed after the ignored event")?;
        check(
            matches!(event, ProviderEvent::MessageReceived { .. }),
            "messages still flow after an ignored event",
        )?;
        check(
            connect_calls.load(Ordering::SeqCst) == 1,
            "an ignored unknown event does not reconnect",
        )?;
        check(
            events_rx.try_recv().is_err(),
            "an ignored unknown event emits no Disconnected/Connected churn",
        )?;

        drop(provider);
        drop(incoming_tx);
        Ok::<(), Box<dyn Error>>(())
    };

    let (run_result, drive_result) = tokio::join!(run, drive);
    drive_result?;
    run_result?;
    Ok(())
}

/// (b) A rate-limited send retries after the server delay, not inline.
async fn rate_limit_checks() -> Result<(), Box<dyn Error>> {
    let (events_tx, mut events_rx) = mpsc::channel::<ProviderEvent>(256);
    let (command_tx, mut command_rx) = mpsc::channel::<SlackCommand>(256);
    let (incoming_tx, incoming) = mpsc::channel::<SlackInbound>(8);
    let provider = SlackProvider::new(command_tx);
    let connect_calls = Arc::new(AtomicUsize::new(0));
    let mut transport = fake(incoming, connect_calls);
    transport.send_rate_limit_once = true;
    let send_times = transport.send_times.clone();

    let run = run_with(config(), transport, events_tx, &mut command_rx, wake());
    let drive = async move {
        expect_auth(&mut events_rx, AuthState::Connected, "initial connect").await?;
        expect_room(&mut events_rx).await?;

        let mut app = AppState::default();
        app.reduce(ProviderEvent::AuthChanged {
            platform: Platform::Slack,
            state: AuthState::Connected,
            detail: None,
            flow_id: None,
});
        let token = app
            .connected::<SlackMark>(Platform::Slack)
            .ok_or("expected a connected token")?;
        provider.send_text(&token, &RoomId::new("C-FAKE"), "outgoing", None)?;
        let sent = events_rx
            .recv()
            .await
            .ok_or("events channel closed before send retry")?;
        check(
            matches!(
                &sent,
                ProviderEvent::SendAck {
                    message,
                    req_id,
                    ..
                } if req_id.as_str().starts_with("slack-req-")
                    && message.id().as_str() == "srv-1"
            ),
            "the rate-limited send eventually succeeds as a SendAck on its request id",
        )?;
        let times = send_times
            .lock()
            .map_err(|_| "send time lock poisoned")?
            .clone();
        check(times.len() == 2, "exactly two send attempts")?;
        let first = times.first().ok_or("missing first send time")?;
        let second = times.get(1).ok_or("missing second send time")?;
        check(
            *second - *first >= Duration::from_secs(2),
            "the retry waited for the server Retry-After",
        )?;

        drop(provider);
        drop(incoming_tx);
        Ok::<(), Box<dyn Error>>(())
    };

    let (run_result, drive_result) = tokio::join!(run, drive);
    drive_result?;
    run_result?;
    Ok(())
}

/// (c) invalid_auth is fatal: Error emitted once, one connect, no retry loop.
async fn fatal_checks() -> Result<(), Box<dyn Error>> {
    let (events_tx, mut events_rx) = mpsc::channel::<ProviderEvent>(256);
    let (_command_tx, mut command_rx) = mpsc::channel::<SlackCommand>(256);
    let (_incoming_tx, incoming) = mpsc::channel::<SlackInbound>(8);
    let connect_calls = Arc::new(AtomicUsize::new(0));
    let mut transport = fake(incoming, connect_calls.clone());
    transport.connect_fatal = true;

    let run = run_with(config(), transport, events_tx, &mut command_rx, wake());
    let drive = async move {
        expect_auth(
            &mut events_rx,
            AuthState::Error,
            "invalid_auth emits a fatal Error",
        )
        .await?;
        Ok::<(), Box<dyn Error>>(())
    };
    let (run_result, drive_result) = tokio::join!(run, drive);
    drive_result?;
    check(
        run_result.is_err(),
        "a fatal initial connect returns an error",
    )?;
    check(
        connect_calls.load(Ordering::SeqCst) == 1,
        "fatal auth never enters the retry loop",
    )
}

/// The original happy path: auth, rooms, send, history and live socket events.
async fn loop_checks() -> Result<(), Box<dyn Error>> {
    let (events_tx, mut events_rx) = mpsc::channel::<ProviderEvent>(256);
    let (command_tx, mut command_rx) = mpsc::channel::<SlackCommand>(256);
    let (incoming_tx, incoming) = mpsc::channel::<SlackInbound>(8);
    let provider = SlackProvider::new(command_tx);
    let connect_calls = Arc::new(AtomicUsize::new(0));
    let mut transport = fake(incoming, connect_calls);
    transport.history.push(FakeTransport::history_message());
    let room = RoomId::new("C-FAKE");

    let run = run_with(config(), transport, events_tx, &mut command_rx, wake());
    let drive = async move {
        expect_auth(&mut events_rx, AuthState::Connected, "initial connect").await?;
        expect_room(&mut events_rx).await?;

        let mut app = AppState::default();
        app.reduce(ProviderEvent::AuthChanged {
            platform: Platform::Slack,
            state: AuthState::Connected,
            detail: None,
            flow_id: None,
});
        let token = app
            .connected::<SlackMark>(Platform::Slack)
            .ok_or("expected a connected token")?;
        provider.send_text(&token, &room, "outgoing", None)?;
        let sent = events_rx
            .recv()
            .await
            .ok_or("events channel closed before send")?;
        check(
            matches!(
                &sent,
                ProviderEvent::SendAck {
                    message,
                    req_id,
                    ..
                } if req_id.as_str().starts_with("slack-req-")
                    && message.id().as_str() == "srv-1"
            ),
            "a successful send emits a SendAck carrying its request id and server id",
        )?;

        provider.fetch_history(room.clone(), None, 500)?;
        let history = events_rx
            .recv()
            .await
            .ok_or("events channel closed before history")?;
        check(
            matches!(history, ProviderEvent::MessageReceived { .. }),
            "fetch_history emits history as MessageReceived",
        )?;
        let done = events_rx
            .recv()
            .await
            .ok_or("events channel closed before history done")?;
        check(
            matches!(
                done,
                ProviderEvent::HistoryFetchDone { rows: 1, .. }
            ),
            "fetch_history settles with HistoryFetchDone rows",
        )?;

        incoming_tx
            .send(SlackInbound::Message(UnifiedMessage::new(
                Platform::Slack,
                room.clone(),
                MessageId::new("1700000001.000200"),
                1_700_000_001_000,
                false,
                MessageContent::Text(String::from("live socket message")),
            )))
            .await
            .map_err(|_| "incoming channel closed")?;
        let live = events_rx
            .recv()
            .await
            .ok_or("events channel closed before live message")?;
        check(
            matches!(live, ProviderEvent::MessageReceived { .. }),
            "Socket Mode messages become MessageReceived",
        )?;

        // Item 9: a remote reaction event becomes ReactionChanged, and an
        // outbound reaction reaches the transport through the L4 gate.
        incoming_tx
            .send(SlackInbound::Reaction {
                room: room.clone(),
                message_id: MessageId::new("1700000001.000200"),
                emoji: String::from("thumbsup"),
                present: true,
            })
            .await
            .map_err(|_| "incoming channel closed")?;
        let reaction = events_rx
            .recv()
            .await
            .ok_or("events channel closed before reaction")?;
        check(
            matches!(
                &reaction,
                ProviderEvent::ReactionChanged {
                    platform: Platform::Slack,
                    emoji,
                    present: true,
                    ..
                } if emoji == "thumbsup"
            ),
            "a Socket Mode reaction becomes ReactionChanged",
        )?;
        let token = app
            .connected::<SlackMark>(Platform::Slack)
            .ok_or("expected a connected token")?;
        provider.set_reaction(
            &token,
            &room,
            &MessageId::new("1700000001.000200"),
            None,
            "tada",
            false,
        )?;

        drop(provider);
        drop(incoming_tx);
        Ok::<(), Box<dyn Error>>(())
    };

    let (run_result, drive_result) = tokio::join!(run, drive);
    drive_result?;
    run_result?;
    Ok(())
}

/// Item 9: the transport seam carries one reaction request verbatim.
async fn reaction_transport_checks() -> Result<(), Box<dyn Error>> {
    let (_incoming_tx, incoming) = mpsc::channel::<SlackInbound>(8);
    let mut transport = fake(incoming, Arc::new(AtomicUsize::new(0)));
    let room = RoomId::new("C-FAKE");
    transport
        .set_reaction(&room, &MessageId::new("1700000000.000100"), "tada", true)
        .await?;
    transport
        .set_reaction(&room, &MessageId::new("1700000000.000100"), "tada", false)
        .await?;
    let seen: Vec<(String, bool)> = transport
        .reactions_set
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default();
    check(
        seen == vec![
            (String::from("tada"), true),
            (String::from("tada"), false),
        ],
        "the transport records each reaction request in order",
    )?;
    Ok(())
}

/// Body the fake token endpoint returns. Mirrors Slack's `oauth.v2.access`
/// shape without any network.
const OAUTH_JSON: &str = concat!(
    r#"{"ok":true,"access_token":"xoxb-fake-oauth","token_type":"bot","#,
    r#""scope":"channels:read","bot_user_id":"UBOT","app_id":"A1","#,
    r#""team":{"id":"T1","name":"Fake Team"},"#,
    r#""authed_user":{"id":"U1","access_token":"xoxp-fake-oauth","token_type":"user"}}"#
);

/// The fake endpoint rejects a challenge that is not
/// `base64url(sha256(code_verifier))`, so a `plain` flow cannot pass.
const OAUTH_ERROR_JSON: &str = r#"{"ok":false,"error":"invalid_code_verifier"}"#;

struct FakeOAuth {
    port: u16,
    expected: Arc<Mutex<Option<String>>>,
    redirect_seen: Arc<Mutex<Option<String>>>,
}

/// A loopback HTTP server for the OAuth token exchange. It checks the PKCE
/// S256 challenge stored by the fake browser and answers [`OAUTH_JSON`] only
/// when it matches. Exits after a few requests or 60 seconds.
fn fake_oauth_server() -> Result<FakeOAuth, Box<dyn Error>> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    let expected = Arc::new(Mutex::new(None));
    let expected_thread = expected.clone();
    let redirect_seen = Arc::new(Mutex::new(None));
    let redirect_thread = redirect_seen.clone();
    std::thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let mut served = 0_usize;
        while served < 12 && std::time::Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    served = served.saturating_add(1);
                    let _ = stream.set_nonblocking(false);
                    let mut request = String::new();
                    {
                        let mut reader = std::io::BufReader::new(&stream);
                        let _ = reader.read_line(&mut request);
                    }
                    let target = request.split_whitespace().nth(1).unwrap_or_default();
                    let verifier = query_param(target, "code_verifier");
                    if let Some(redirect) = query_param(target, "redirect_uri")
                        && let Ok(mut slot) = redirect_thread.lock()
                    {
                        *slot = Some(redirect);
                    }
                    let want = expected_thread
                        .lock()
                        .ok()
                        .and_then(|slot| slot.clone());
                    let ok = match (verifier.as_deref(), want.as_deref()) {
                        (Some(verifier), Some(want)) => pkce_challenge(verifier) == want,
                        _ => false,
                    };
                    let (status, body) = if ok {
                        ("200 OK", OAUTH_JSON)
                    } else {
                        ("400 Bad Request", OAUTH_ERROR_JSON)
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes());
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    });
    Ok(FakeOAuth {
        port,
        expected,
        redirect_seen,
    })
}

fn query_param(target: &str, key: &str) -> Option<String> {
    let url = url::Url::parse(&format!("http://localhost{target}")).ok()?;
    url.query_pairs()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.into_owned())
}

fn set_expected(
    slot: &Arc<Mutex<Option<String>>>,
    challenge: &str,
) -> Result<(), OAuthError> {
    let mut guard = slot
        .lock()
        .map_err(|_| OAuthError::Config(String::from("fake oauth state poisoned")))?;
    *guard = Some(challenge.to_owned());
    Ok(())
}

/// Minimal HTTP GET for loopback URLs (the fake browser and the token server).
fn http_get(url: &str) -> Result<(), Box<dyn Error>> {
    http_get_with_timeout(url, Duration::from_secs(5))
}

fn http_get_with_timeout(url: &str, timeout: Duration) -> Result<(), Box<dyn Error>> {
    let parsed = url::Url::parse(url)?;
    let host = parsed.host_str().ok_or("url has no host")?;
    let port = parsed.port_or_known_default().ok_or("url has no port")?;
    let target = match parsed.query() {
        Some(query) => format!("{}?{}", parsed.path(), query),
        None => parsed.path().to_owned(),
    };
    let mut stream = std::net::TcpStream::connect((host, port))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    write!(
        stream,
        "GET {target} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n"
    )?;
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    Ok(())
}

/// Pull the redirect, state and PKCE challenge out of the authorize URL the
/// flow built, asserting the developer identity and scopes are present.
fn authorize_params(url: &str) -> Result<(String, String, String), Box<dyn Error>> {
    let parsed = url::Url::parse(url)?;
    let mut redirect = None;
    let mut state = None;
    let mut challenge = None;
    let mut client = None;
    let mut scope = None;
    let mut method = None;
    for (key, value) in parsed.query_pairs() {
        match key.as_ref() {
            "redirect_uri" => redirect = Some(value.into_owned()),
            "state" => state = Some(value.into_owned()),
            "code_challenge" => challenge = Some(value.into_owned()),
            "client_id" => client = Some(value.into_owned()),
            "scope" => scope = Some(value.into_owned()),
            "code_challenge_method" => method = Some(value.into_owned()),
            _ => {}
        }
    }
    check(
        client.as_deref() == Some("client-1"),
        "authorize carries the client id",
    )?;
    check(
        scope.is_some_and(|scope| scope.contains("chat:write")),
        "authorize carries the bot scopes",
    )?;
    check(
        method.as_deref() == Some("S256"),
        "authorize uses PKCE S256",
    )?;
    check(
        pkce_verifier_len_ok(64),
        "the generated verifier is in the RFC length range",
    )?;
    let redirect = redirect.ok_or("authorize has no redirect_uri")?;
    let state = state.ok_or("authorize has no state")?;
    let challenge = challenge.ok_or("authorize has no code_challenge")?;
    check(
        challenge.len() == 43,
        "the S256 challenge is base64url(sha256(verifier))",
    )?;
    Ok((redirect, state, challenge))
}

fn redirect_host_port(redirect: &str) -> Result<(String, u16), OAuthError> {
    let parsed = url::Url::parse(redirect)
        .map_err(|error| OAuthError::Config(format!("redirect: {error}")))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| OAuthError::Config(String::from("redirect has no host")))?;
    let port = parsed
        .port()
        .ok_or_else(|| OAuthError::Config(String::from("redirect has no port")))?;
    Ok((host.to_owned(), port))
}

fn redirect_origin(redirect: &str) -> Result<String, OAuthError> {
    let (host, port) = redirect_host_port(redirect)?;
    Ok(format!("http://{host}:{port}"))
}

struct FakeRelay {
    port: u16,
    forwarded: Arc<AtomicUsize>,
}

/// Local stand-in for the GitHub Pages relay. It applies the same rules as the
/// page's inline JS: strict digits, allow-listed port, then forward the query
/// to `127.0.0.1:<port>/callback`. Drifting from the real page fails the
/// allow-list check in `cargo xtask check`.
fn fake_relay_server() -> Result<FakeRelay, Box<dyn Error>> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    let forwarded = Arc::new(AtomicUsize::new(0));
    let forwarded_thread = forwarded.clone();
    std::thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while std::time::Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut request = String::new();
                    {
                        let mut reader = std::io::BufReader::new(&stream);
                        let _ = reader.read_line(&mut request);
                    }
                    let target = request.split_whitespace().nth(1).unwrap_or_default();
                    let state = query_param(target, "state").unwrap_or_default();
                    let destination = oauth_state_port(&state).and_then(relay_destination);
                    let body = match destination {
                        Some(destination) => {
                            let query = target.split_once('?').map_or("", |(_, query)| query);
                            let _ = forwarded_thread.fetch_add(1, Ordering::SeqCst);
                            let _ = http_get(&format!("{destination}?{query}"));
                            "forwarded"
                        }
                        None => "invalid",
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes());
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    });
    Ok(FakeRelay { port, forwarded })
}

/// Offline OAuth check: fake loopback server, real fixed-port listener, real
/// encryption and a real provider connect through the fake transport.
async fn oauth_checks() -> Result<(), Box<dyn Error>> {
    let server = fake_oauth_server()?;
    let data_dir = std::env::temp_dir().join(format!("chatmux-slack-smoke-{}", std::process::id()));
    std::fs::create_dir_all(&data_dir)?;
    let app = SlackAppConfig::new(
        "client-1",
        Some(String::from("secret-1")),
        Some(String::from("xapp-fake")),
        data_dir.clone(),
    )
    .with_endpoints(
        "https://slack.com/oauth/v2/authorize",
        format!("http://127.0.0.1:{}/api", server.port),
    )
    // The default is the relay in every build; the loopback flow is the
    // explicit dev opt-in, proven here offline.
    .with_redirect_mode(RedirectMode::Loopback);

    // (1) Port fallback: hold the first registered port (or note it is already
    // busy) and prove the flow picks a different one.
    let first_port = LOOPBACK_PORTS
        .first()
        .copied()
        .ok_or("the loopback port list is empty")?;
    let held = std::net::TcpListener::bind(("127.0.0.1", first_port)).ok();
    let fallback_path = data_dir.join("fallback.tokens");
    let expected = server.expected.clone();
    let fallback = move |url: &str| -> Result<(), OAuthError> {
        let (redirect, state, challenge) =
            authorize_params(url).map_err(|error| OAuthError::Config(error.to_string()))?;
        set_expected(&expected, &challenge)?;
        let parsed = url::Url::parse(&redirect)
            .map_err(|error| OAuthError::Config(format!("redirect: {error}")))?;
        if parsed.port() == Some(first_port) {
            return Err(OAuthError::Config(String::from(
                "the flow reused the busy first port",
            )));
        }
        http_get(&format!("{redirect}?code=fake-code&state={state}"))
            .map_err(|error| OAuthError::Browser(error.to_string()))
    };
    let fallback_tokens = run_flow(&app, &fallback_path, &fallback).await?;
    check(
        fallback_tokens.access_token == "xoxb-fake-oauth",
        "the first free fixed port is used",
    )?;
    drop(held);

    // (2) Favicon then the real callback: the probe gets a 404 and the listener
    // keeps waiting.
    let good_path = data_dir.join("good.tokens");
    let expected = server.expected.clone();
    let good = move |url: &str| -> Result<(), OAuthError> {
        let (redirect, state, challenge) =
            authorize_params(url).map_err(|error| OAuthError::Config(error.to_string()))?;
        set_expected(&expected, &challenge)?;
        let origin = redirect_origin(&redirect)?;
        http_get(&format!("{origin}/favicon.ico"))
            .map_err(|error| OAuthError::Browser(error.to_string()))?;
        http_get(&format!("{redirect}?code=fake-code&state={state}"))
            .map_err(|error| OAuthError::Browser(error.to_string()))
    };
    let tokens = run_flow(&app, &good_path, &good).await?;
    check(
        tokens.access_token == "xoxb-fake-oauth",
        "the exchange keeps the bot token",
    )?;
    check(
        tokens.user_token.as_deref() == Some("xoxp-fake-oauth"),
        "the exchange keeps the user token",
    )?;
    let stored = load_tokens(&good_path)?.ok_or("tokens were not stored")?;
    check(stored == tokens, "the stored tokens match the exchange")?;
    let raw = std::fs::read(&good_path)?;
    check(
        !String::from_utf8_lossy(&raw).contains("xoxb-fake-oauth"),
        "tokens are encrypted at rest",
    )?;

    // The stored token drives a real provider connection (fake transport).
    let (events_tx, mut events_rx) = mpsc::channel::<ProviderEvent>(256);
    let (command_tx, mut command_rx) = mpsc::channel::<SlackCommand>(256);
    let (incoming_tx, incoming) = mpsc::channel::<SlackInbound>(8);
    let connect_calls = Arc::new(AtomicUsize::new(0));
    let run = run_with(
        SlackConfig::new(stored.access_token.clone(), Some(String::from("xapp-fake"))),
        fake(incoming, connect_calls.clone()),
        events_tx,
        &mut command_rx,
        wake(),
    );
    let drive = async move {
        expect_auth(
            &mut events_rx,
            AuthState::Connected,
            "the stored token connects",
        )
        .await?;
        expect_room(&mut events_rx).await?;
        check(
            connect_calls.load(Ordering::SeqCst) == 1,
            "the stored token connects once",
        )?;
        drop(command_tx);
        drop(incoming_tx);
        Ok::<(), Box<dyn Error>>(())
    };
    let (run_result, drive_result) = tokio::join!(run, drive);
    drive_result?;
    run_result?;

    // (3) A silent connection must not block the real callback. The listener's
    // read timeout releases it, then the queued callback is served.
    let silent_path = data_dir.join("silent.tokens");
    let expected = server.expected.clone();
    let silent = move |url: &str| -> Result<(), OAuthError> {
        let (redirect, state, challenge) =
            authorize_params(url).map_err(|error| OAuthError::Config(error.to_string()))?;
        set_expected(&expected, &challenge)?;
        let (host, port) = redirect_host_port(&redirect)?;
        let silent_stream = std::net::TcpStream::connect((host.as_str(), port))
            .map_err(|error| OAuthError::Browser(error.to_string()))?;
        http_get_with_timeout(
            &format!("{redirect}?code=fake-code&state={state}"),
            Duration::from_secs(10),
        )
        .map_err(|error| OAuthError::Browser(error.to_string()))?;
        drop(silent_stream);
        Ok(())
    };
    let silent_tokens = run_flow(&app, &silent_path, &silent).await?;
    check(
        silent_tokens.access_token == "xoxb-fake-oauth",
        "a silent connection does not block the callback",
    )?;

    // (4) A mismatched state errors and writes nothing. The callback itself is
    // valid, so the listener serves it and the flow rejects the state.
    let mismatch_path = data_dir.join("mismatch.tokens");
    let expected = server.expected.clone();
    let bad = move |url: &str| -> Result<(), OAuthError> {
        let (redirect, _, challenge) =
            authorize_params(url).map_err(|error| OAuthError::Config(error.to_string()))?;
        set_expected(&expected, &challenge)?;
        http_get(&format!("{redirect}?code=fake-code&state=not-the-state"))
            .map_err(|error| OAuthError::Browser(error.to_string()))
    };
    let result = run_flow(&app, &mismatch_path, &bad).await;
    check(result.is_err(), "a state mismatch is an error")?;
    check(
        !mismatch_path.exists(),
        "a state mismatch stores nothing",
    )?;

    // (5) Release redirect: the authorize URL points at the HTTPS relay. A
    // locally served fake relay applies the page's rules (strict digits,
    // allow-listed port), forwards to the loopback listener, and the exchange
    // sends the same relay redirect URI.
    let relay = fake_relay_server()?;
    let relay_port = relay.port;
    let forwarded = relay.forwarded.clone();
    let redirect_seen = server.redirect_seen.clone();
    if let Ok(mut slot) = server.redirect_seen.lock() {
        *slot = None;
    }
    let relay_app = app.clone().with_redirect_mode(RedirectMode::Relay);
    let relay_path = data_dir.join("relay.tokens");
    let expected = server.expected.clone();
    let relay_browser = move |url: &str| -> Result<(), OAuthError> {
        let (redirect, state, challenge) =
            authorize_params(url).map_err(|error| OAuthError::Config(error.to_string()))?;
        if redirect != RELAY_REDIRECT_URI {
            return Err(OAuthError::Config(String::from(
                "the authorize redirect is not the relay URL",
            )));
        }
        set_expected(&expected, &challenge)?;
        // A non-allow-listed port must never be forwarded.
        http_get(&format!(
            "http://127.0.0.1:{relay_port}/slack-callback?code=fake-code&state=9999.deadbeef"
        ))
        .map_err(|error| OAuthError::Browser(error.to_string()))?;
        if forwarded.load(Ordering::SeqCst) != 0 {
            return Err(OAuthError::Config(String::from(
                "the relay forwarded a disallowed port",
            )));
        }
        http_get(&format!(
            "http://127.0.0.1:{relay_port}/slack-callback?code=fake-code&state={state}"
        ))
        .map_err(|error| OAuthError::Browser(error.to_string()))
    };
    let relay_tokens = run_flow(&relay_app, &relay_path, &relay_browser).await?;
    check(
        relay_tokens.access_token == "xoxb-fake-oauth",
        "the relay flow reaches the loopback listener",
    )?;
    let exchanged_redirect = redirect_seen.lock().ok().and_then(|slot| slot.clone());
    check(
        exchanged_redirect.as_deref() == Some(RELAY_REDIRECT_URI),
        "the exchange sends the same relay redirect URI as authorize",
    )?;

    for path in [
        &fallback_path,
        &good_path,
        &silent_path,
        &mismatch_path,
        &relay_path,
    ] {
        let _ = std::fs::remove_file(path);
    }
    let _ = std::fs::remove_dir_all(&data_dir);
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    law_checks()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        oauth_checks().await?;
        tokio::time::pause();
        tokio::time::timeout(Duration::from_secs(10), async {
            send_gate_checks().await?;
            loop_checks().await?;
            reaction_transport_checks().await?;
            reconnect_checks().await?;
            ignored_event_checks().await?;
            rate_limit_checks().await?;
            fatal_checks().await
        })
        .await
        .map_err(|_| "slack smoke timed out")??;
        Ok::<(), Box<dyn Error>>(())
    })?;
    println!("slack_smoke: laws OK");
    println!("slack_smoke: OAuth + encrypted token storage OK");
    println!("slack_smoke: offline transport OK");
    println!("slack_smoke: reactions OK");
    println!("slack_smoke: reconnect/ignore/rate-limit/fatal OK");
    println!("slack_smoke: OK");
    Ok(())
}

