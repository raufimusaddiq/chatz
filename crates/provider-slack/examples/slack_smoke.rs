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
use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use chat_core::{
    AppState, AuthState, ChatProvider, MessageContent, MessageId, Platform, ProviderEvent, Room,
    RoomId, UnifiedMessage,
};
use provider_slack::{
    SlackAuth, SlackBackoff, SlackCommand, SlackConfig, SlackError, SlackErrorClass,
    SlackErrorKind, SlackMark, SlackProvider, SlackSocketAction, SlackSocketError, SlackTransport,
    classify_socket_error, resolve_token, run_with, slack_auth_transition, slack_backoff_after,
    slack_bump_backoff, slack_error_class, slack_history_limit, slack_initial_backoff,
    slack_retry_after, slack_should_retry, slack_socket_disconnect_state, slack_socket_error_class,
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
    incoming: mpsc::Receiver<UnifiedMessage>,
    connect_calls: Arc<AtomicUsize>,
    connect_fatal: bool,
    next_errors: VecDeque<SlackError>,
    send_rate_limit_once: bool,
    send_attempts: usize,
    send_times: Arc<Mutex<Vec<tokio::time::Instant>>>,
}

impl FakeTransport {
    fn new(
        incoming: mpsc::Receiver<UnifiedMessage>,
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

    async fn next_message(&mut self) -> Result<Option<UnifiedMessage>, SlackError> {
        if let Some(error) = self.next_errors.pop_front() {
            return Err(error);
        }
        Ok(self.incoming.recv().await)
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

    let env = |key: &str| match key {
        "CHATMUX_SLACK_TOKEN" => Some(String::from("  ")),
        "SLACK_BOT_TOKEN" => Some(String::from("xoxb-fake")),
        _ => None,
    };
    check(
        resolve_token(env).as_deref() == Some("xoxb-fake"),
        "blank env values are skipped",
    )?;
    check(
        resolve_token(|_| None).is_none(),
        "missing token is reported, never invented",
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
    provider.send_text(&token, &room, "hello from the smoke")?;
    match command_rx.try_recv() {
        Ok(SlackCommand::SendText {
            room: sent, text, ..
        }) => {
            check(sent == room, "send_text keeps the room")?;
            check(text == "hello from the smoke", "send_text keeps the body")?;
        }
        other => return Err(format!("expected SendText, got {other:?}").into()),
    }
    Ok(())
}

/// Shared setup for the async scenarios.
fn fake(
    incoming: mpsc::Receiver<UnifiedMessage>,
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
    let (command_tx, command_rx) = mpsc::channel::<SlackCommand>(256);
    let (incoming_tx, incoming) = mpsc::channel::<UnifiedMessage>(8);
    let provider = SlackProvider::new(command_tx);
    let connect_calls = Arc::new(AtomicUsize::new(0));
    let mut transport = fake(incoming, connect_calls.clone());
    transport.next_errors.push_back(SlackError::Retryable {
        detail: String::from("socket closed"),
    });

    let run = run_with(config(), transport, events_tx, command_rx, wake());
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
    let (command_tx, command_rx) = mpsc::channel::<SlackCommand>(256);
    let (incoming_tx, incoming) = mpsc::channel::<UnifiedMessage>(8);
    let provider = SlackProvider::new(command_tx);
    let connect_calls = Arc::new(AtomicUsize::new(0));
    let transport = fake(incoming, connect_calls.clone());
    let room = RoomId::new("C-FAKE");

    let run = run_with(config(), transport, events_tx, command_rx, wake());
    let drive = async move {
        expect_auth(&mut events_rx, AuthState::Connected, "initial connect").await?;
        expect_room(&mut events_rx).await?;

        incoming_tx
            .send(UnifiedMessage::new(
                Platform::Slack,
                room,
                MessageId::new("1700000002.000300"),
                1_700_000_002_000,
                false,
                MessageContent::Text(String::from("after the ignored event")),
            ))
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
    let (command_tx, command_rx) = mpsc::channel::<SlackCommand>(256);
    let (incoming_tx, incoming) = mpsc::channel::<UnifiedMessage>(8);
    let provider = SlackProvider::new(command_tx);
    let connect_calls = Arc::new(AtomicUsize::new(0));
    let mut transport = fake(incoming, connect_calls);
    transport.send_rate_limit_once = true;
    let send_times = transport.send_times.clone();

    let run = run_with(config(), transport, events_tx, command_rx, wake());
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
        provider.send_text(&token, &RoomId::new("C-FAKE"), "outgoing")?;
        let sent = events_rx
            .recv()
            .await
            .ok_or("events channel closed before send retry")?;
        check(
            matches!(sent, ProviderEvent::MessageReceived { .. }),
            "the rate-limited send eventually succeeds",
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
    let (_command_tx, command_rx) = mpsc::channel::<SlackCommand>(256);
    let (_incoming_tx, incoming) = mpsc::channel::<UnifiedMessage>(8);
    let connect_calls = Arc::new(AtomicUsize::new(0));
    let mut transport = fake(incoming, connect_calls.clone());
    transport.connect_fatal = true;

    let run = run_with(config(), transport, events_tx, command_rx, wake());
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
    let (command_tx, command_rx) = mpsc::channel::<SlackCommand>(256);
    let (incoming_tx, incoming) = mpsc::channel::<UnifiedMessage>(8);
    let provider = SlackProvider::new(command_tx);
    let connect_calls = Arc::new(AtomicUsize::new(0));
    let mut transport = fake(incoming, connect_calls);
    transport.history.push(FakeTransport::history_message());
    let room = RoomId::new("C-FAKE");

    let run = run_with(config(), transport, events_tx, command_rx, wake());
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
        provider.send_text(&token, &room, "outgoing")?;
        let sent = events_rx
            .recv()
            .await
            .ok_or("events channel closed before send")?;
        check(
            matches!(sent, ProviderEvent::MessageReceived { .. }),
            "a successful send emits MessageReceived",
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
            .send(UnifiedMessage::new(
                Platform::Slack,
                room.clone(),
                MessageId::new("1700000001.000200"),
                1_700_000_001_000,
                false,
                MessageContent::Text(String::from("live socket message")),
            ))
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

        drop(provider);
        drop(incoming_tx);
        Ok::<(), Box<dyn Error>>(())
    };

    let (run_result, drive_result) = tokio::join!(run, drive);
    drive_result?;
    run_result?;
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    law_checks()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        tokio::time::pause();
        tokio::time::timeout(Duration::from_secs(10), async {
            send_gate_checks().await?;
            loop_checks().await?;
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
    println!("slack_smoke: offline transport OK");
    println!("slack_smoke: reconnect/ignore/rate-limit/fatal OK");
    println!("slack_smoke: OK");
    Ok(())
}

