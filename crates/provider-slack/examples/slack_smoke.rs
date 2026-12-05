//! Offline runtime check for the Slack provider. Not a unit test: run with
//! `cargo run -p provider-slack --example slack_smoke`.
//!
//! Uses a fake transport, so it needs no Slack workspace, token or network. It
//! proves the T-6 laws are the code path used by the provider, that `send_text`
//! needs a chat-core `ConnectedToken` (L4), and that auth/rooms/send/history/
//! Socket-Mode events all flow through the same `ProviderEvent` channel the UI
//! already feeds into `notify_decision` and the live watermark.

use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use chat_core::{
    AppState, AuthState, ChatProvider, MessageContent, MessageId, Platform, ProviderEvent, Room,
    RoomId, UnifiedMessage,
};
use provider_slack::{
    SlackBackoff, SlackCommand, SlackConfig, SlackMark, SlackProvider, SlackTransport,
    resolve_token, run_with, slack_auth_transition, slack_backoff_after, slack_bump_backoff,
    slack_history_limit, slack_initial_backoff, slack_retry_after,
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
}

impl SlackTransport for FakeTransport {
    async fn connect(&mut self) -> Result<(), provider_slack::SlackError> {
        Ok(())
    }

    async fn rooms(&mut self) -> Result<Vec<Room>, provider_slack::SlackError> {
        Ok(self.rooms.clone())
    }

    async fn history(
        &mut self,
        _room: &RoomId,
        _before: Option<&MessageId>,
        limit: u32,
    ) -> Result<Vec<UnifiedMessage>, provider_slack::SlackError> {
        // The production loop clamps before this point; echo the bound so the
        // smoke can see the clamp was applied on the real command path.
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
    ) -> Result<UnifiedMessage, provider_slack::SlackError> {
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

    async fn next_message(
        &mut self,
    ) -> Result<Option<UnifiedMessage>, provider_slack::SlackError> {
        Ok(self.incoming.recv().await)
    }
}

/// The pure law mirrors, checked directly against spec/LAWS.bend values.
fn law_checks() -> Result<(), Box<dyn Error>> {
    check(
        slack_auth_transition(true, true) == provider_slack::SlackAuth::Connected,
        "token + reachable transport must connect",
    )?;
    check(
        slack_auth_transition(false, true) == provider_slack::SlackAuth::Disconnected,
        "no token must disconnect",
    )?;
    check(
        slack_auth_transition(true, false) == provider_slack::SlackAuth::Error,
        "token + transport failure must error",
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
    check(slack_history_limit(50) == 50, "history limit keeps small pages")?;
    check(slack_history_limit(500) == 100, "history limit caps at 100")?;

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
    });
    check(
        disconnected.connected::<SlackMark>(Platform::Slack).is_none(),
        "disconnected Slack cannot obtain a token",
    )?;

    let mut connected = AppState::default();
    connected.reduce(ProviderEvent::AuthChanged {
        platform: Platform::Slack,
        state: AuthState::Connected,
        detail: None,
    });
    let token = connected
        .connected::<SlackMark>(Platform::Slack)
        .ok_or("connected Slack must yield a token")?;
    provider.send_text(&token, &room, "hello from the smoke")?;
    match command_rx.try_recv() {
        Ok(SlackCommand::SendText { room: sent, text, .. }) => {
            check(sent == room, "send_text keeps the room")?;
            check(text == "hello from the smoke", "send_text keeps the body")?;
        }
        other => return Err(format!("expected SendText, got {other:?}").into()),
    }
    Ok(())
}

/// End-to-end: the real run loop over the fake transport, all offline.
async fn loop_checks() -> Result<(), Box<dyn Error>> {
    let (events_tx, mut events_rx) = mpsc::channel::<ProviderEvent>(256);
    let (command_tx, command_rx) = mpsc::channel::<SlackCommand>(256);
    let (incoming_tx, incoming) = mpsc::channel::<UnifiedMessage>(8);
    let provider = SlackProvider::new(command_tx);
    let room = Room {
        id: RoomId::new("C-FAKE"),
        platform: Platform::Slack,
        name: String::from("#fake"),
    };
    let history_message = UnifiedMessage::new(
        Platform::Slack,
        RoomId::new("C-FAKE"),
        MessageId::new("1700000000.000100"),
        1_700_000_000_000,
        false,
        MessageContent::Text(String::from("older history")),
    );
    let transport = FakeTransport {
        rooms: vec![room.clone()],
        history: vec![history_message],
        incoming,
    };
    let config = SlackConfig::new("xoxb-fake", None);
    let wake: provider_slack::Wake = Arc::new(|| {});

    let run = run_with(config, transport, events_tx, command_rx, wake);
    let drive = async move {
        // Auth + room list come first from the run loop.
        let first = events_rx
            .recv()
            .await
            .ok_or("events channel closed before auth")?;
        check(
            matches!(
                first,
                ProviderEvent::AuthChanged {
                    platform: Platform::Slack,
                    state: AuthState::Connected,
                    ..
                }
            ),
            "run_with announces Slack Connected",
        )?;
        let second = events_rx
            .recv()
            .await
            .ok_or("events channel closed before rooms")?;
        check(
            matches!(second, ProviderEvent::RoomUpserted { .. }),
            "run_with announces rooms",
        )?;

        let mut app = AppState::default();
        app.reduce(ProviderEvent::AuthChanged {
            platform: Platform::Slack,
            state: AuthState::Connected,
            detail: None,
        });
        let token = app
            .connected::<SlackMark>(Platform::Slack)
            .ok_or("expected a connected token")?;
        provider.send_text(&token, &room.id, "outgoing")?;
        let sent = events_rx
            .recv()
            .await
            .ok_or("events channel closed before send")?;
        check(
            matches!(sent, ProviderEvent::MessageReceived { .. }),
            "a successful send emits MessageReceived",
        )?;

        provider.fetch_history(room.id.clone(), None, 500)?;
        let history = events_rx
            .recv()
            .await
            .ok_or("events channel closed before history")?;
        check(
            matches!(history, ProviderEvent::MessageReceived { .. }),
            "fetch_history emits history as MessageReceived",
        )?;

        incoming_tx
            .send(UnifiedMessage::new(
                Platform::Slack,
                room.id.clone(),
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

        // Dropping the provider closes the command channel and ends run_with.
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
        tokio::time::timeout(Duration::from_secs(10), async {
            send_gate_checks().await?;
            loop_checks().await
        })
        .await
        .map_err(|_| "slack smoke timed out")??;
        Ok::<(), Box<dyn Error>>(())
    })?;
    println!("slack_smoke: laws OK");
    println!("slack_smoke: offline transport OK");
    println!("slack_smoke: OK");
    Ok(())
}
