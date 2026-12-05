//! Runtime check for the auth state machine + provider wiring. Not a unit test:
//! run with `cargo run -p provider-telegram --example auth_flow_smoke`.
//!
//! Proves the Bend auth laws are the code path used by the real reducer, and
//! that send_text is only reachable with a ConnectedToken (L4).

use std::error::Error;

use chat_core::{
    AppAction, AppState, AuthInput, AuthState, ChatProvider, Platform, ProviderEvent, RoomId,
};
use provider_telegram::{TelegramCommand, TelegramMark, TelegramProvider};

fn check(condition: bool, message: &str) -> Result<(), Box<dyn Error>> {
    if condition {
        Ok(())
    } else {
        Err(message.to_owned().into())
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut app = AppState::default();
    check(
        app.auth_state(Platform::Telegram) == AuthState::Disconnected,
        "telegram must start disconnected",
    )?;

    app.reduce(ProviderEvent::AuthChanged {
        platform: Platform::Telegram,
        state: AuthState::WaitingForPhone,
        detail: None,
    });

    // A code on the phone screen is a no-op (mismatch law).
    app.reduce(AppAction::AuthInput {
        platform: Platform::Telegram,
        input: AuthInput::Code(String::from("00000")),
    });
    check(
        app.auth_state(Platform::Telegram) == AuthState::WaitingForPhone,
        "code must not skip the phone step",
    )?;

    app.reduce(AppAction::AuthInput {
        platform: Platform::Telegram,
        input: AuthInput::Phone(String::from("+15551234567")),
    });
    check(
        app.auth_state(Platform::Telegram) == AuthState::WaitingForCode,
        "phone must advance to waiting_for_code",
    )?;

    app.reduce(AppAction::AuthInput {
        platform: Platform::Telegram,
        input: AuthInput::Code(String::from("12345")),
    });
    check(
        app.auth_state(Platform::Telegram) == AuthState::WaitingForPassword,
        "code must advance to waiting_for_password",
    )?;
    check(
        app.connected::<TelegramMark>(Platform::Telegram).is_none(),
        "L4: no token before the password step",
    )?;

    app.reduce(AppAction::AuthInput {
        platform: Platform::Telegram,
        input: AuthInput::Password(String::from("hunter2")),
    });
    // L4: the password input only records the attempt. It must NOT produce
    // Connected or a token before the provider confirms.
    check(
        app.auth_state(Platform::Telegram) == AuthState::WaitingForPassword,
        "password input must not connect on its own",
    )?;
    check(
        app.connected::<TelegramMark>(Platform::Telegram).is_none(),
        "L4: password input must not issue a token",
    )?;

    // Only the provider's confirmed event moves the slot to Connected.
    app.reduce(ProviderEvent::AuthChanged {
        platform: Platform::Telegram,
        state: AuthState::Connected,
        detail: None,
    });
    check(
        app.auth_state(Platform::Telegram) == AuthState::Connected,
        "provider confirmation must connect",
    )?;
    let token = app
        .connected::<TelegramMark>(Platform::Telegram)
        .ok_or("L4: connected state must issue a token")?;

    // Provider wiring: the token is accepted by send_text and enqueues a
    // bounded command for the worker. No network is touched.
    let (command_tx, mut command_rx) = tokio::sync::mpsc::channel::<TelegramCommand>(256);
    let provider = TelegramProvider::new(command_tx);
    provider.send_text(&token, &RoomId::new("smoke-room"), "hello")?;
    match command_rx.try_recv()? {
        TelegramCommand::SendText { room, text, .. } => {
            check(room.as_str() == "smoke-room", "room id must round-trip")?;
            check(text == "hello", "text must round-trip")?;
        }
        other => return Err(format!("unexpected command: {other:?}").into()),
    }

    // Error retries from the phone screen; codes stay inert.
    let mut retry = AppState::default();
    retry.reduce(ProviderEvent::AuthChanged {
        platform: Platform::Telegram,
        state: AuthState::Error,
        detail: None,
    });
    retry.reduce(AppAction::AuthInput {
        platform: Platform::Telegram,
        input: AuthInput::Phone(String::from("+15551234567")),
    });
    check(
        retry.auth_state(Platform::Telegram) == AuthState::WaitingForPhone,
        "phone must restart an errored flow",
    )?;

    println!("auth_flow_smoke: OK");
    Ok(())
}
