//! Runtime check for the auth state machine + provider wiring. Not a unit test:
//! run with `cargo run -p provider-telegram --example auth_flow_smoke`.
//!
//! Proves the Bend auth laws are the code path used by the real reducer, that
//! send_text is only reachable with a ConnectedToken (L4), and that the
//! credential order is env > config file > build-time values.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use chat_core::{
    AppAction, AppState, AuthInput, AuthState, ChatProvider, Platform, ProviderEvent, RoomId,
};
use provider_telegram::{
    CredPair, CredResolution, TelegramCommand, TelegramConfig, TelegramError, TelegramMark,
    TelegramProvider, has_baked_credentials, resolve_credentials, resolve_source,
};

/// Fake values only. The real developer credentials are never read here.
const FAKE_ENV_ID: &str = "123456";
const FAKE_ENV_HASH: &str = "0123456789abcdef0123456789abcdef";
const FAKE_FILE_ID: i32 = 654321;
const FAKE_FILE_HASH: &str = "fedcba9876543210fedcba9876543210";
const FAKE_BAKED_ID: &str = "111222";
const FAKE_BAKED_HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const CHILD_FLAG: &str = "--config-child";

fn check(condition: bool, message: &str) -> Result<(), Box<dyn Error>> {
    if condition {
        Ok(())
    } else {
        Err(message.to_owned().into())
    }
}

/// Fresh scratch dir per run; `ChatMux` is the app data dir inside it.
fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("chatz-tg-smoke-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    dir.join("ChatMux")
}

fn write_config(data_dir: &Path) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(data_dir)?;
    fs::write(
        data_dir.join("telegram.json"),
        format!(r#"{{"api_id":{FAKE_FILE_ID},"api_hash":"{FAKE_FILE_HASH}"}}"#),
    )?;
    Ok(())
}

/// Proven against the pure resolver, so no process environment is mutated.
fn config_order_checks() -> Result<(), Box<dyn Error>> {
    let data_dir = scratch_dir("order");
    let none = |_: &str| None;
    let env = |key: &str| match key {
        "TG_API_ID" => Some(String::from(FAKE_ENV_ID)),
        "TG_API_HASH" => Some(String::from(FAKE_ENV_HASH)),
        _ => None,
    };

    // 1. Nothing anywhere: a clear, developer-facing error.
    match resolve_credentials(&data_dir, none, None) {
        Err(TelegramError::MissingCredentials) => {}
        other => return Err(format!("expected MissingCredentials, got {other:?}").into()),
    }

    // 2. Baked values are the last resort.
    let (id, hash) = resolve_credentials(&data_dir, none, Some((FAKE_BAKED_ID, FAKE_BAKED_HASH)))?;
    check(
        id == FAKE_BAKED_ID.parse::<i32>()? && hash == FAKE_BAKED_HASH,
        "baked values must be used when nothing overrides them",
    )?;

    // 3. The config file beats the baked pair.
    write_config(&data_dir)?;
    let (id, hash) = resolve_credentials(&data_dir, none, Some((FAKE_BAKED_ID, FAKE_BAKED_HASH)))?;
    check(
        id == FAKE_FILE_ID && hash == FAKE_FILE_HASH,
        "the config file must beat the baked values",
    )?;

    // 4. Runtime env beats the file.
    let (id, hash) = resolve_credentials(&data_dir, env, Some((FAKE_BAKED_ID, FAKE_BAKED_HASH)))?;
    check(
        id == FAKE_ENV_ID.parse::<i32>()? && hash == FAKE_ENV_HASH,
        "runtime env must beat the config file",
    )?;

    // 5. An invalid baked id is a clear config error, not a panic.
    let bad = scratch_dir("bad-baked");
    match resolve_credentials(&bad, none, Some(("not-a-number", FAKE_BAKED_HASH))) {
        Err(TelegramError::Config(message)) if message.contains("CHATZ_TG_API_ID") => {}
        other => {
            return Err(format!("invalid baked id must be a config error, got {other:?}").into());
        }
    }

    // 6. Half an env pair is a clear config error, not a fallback.
    let half = |key: &str| match key {
        "TG_API_ID" => Some(String::from(FAKE_ENV_ID)),
        _ => None,
    };
    match resolve_credentials(&data_dir, half, None) {
        Err(TelegramError::Config(message)) if message.contains("both") => {}
        other => {
            return Err(format!("half an env pair must be a config error, got {other:?}").into());
        }
    }

    // 7. Debug never prints the hash.
    let config = TelegramConfig {
        api_id: id,
        api_hash: hash.clone(),
        data_dir,
    };
    check(
        !format!("{config:?}").contains(&hash),
        "Debug must redact the api hash",
    )?;

    // 8. A half telegram.json is a clear config error (cred_file_half_is_error).
    let half_file = scratch_dir("half-file");
    write_config(&half_file)?;
    fs::write(half_file.join("telegram.json"), r#"{"api_id":123}"#)?;
    match resolve_credentials(&half_file, none, None) {
        Err(TelegramError::Config(message)) if message.contains("both") => {}
        other => {
            return Err(format!("half telegram.json must be a config error, got {other:?}").into());
        }
    }

    // 9. Release builds ignore env and file overrides: baked wins, no baked is
    //    missing.
    check(
        resolve_source(
            false,
            CredPair::Present,
            CredPair::Present,
            CredPair::Present,
        ) == CredResolution::Baked,
        "release must ignore env and file overrides",
    )?;
    check(
        resolve_source(
            false,
            CredPair::Present,
            CredPair::Present,
            CredPair::Absent,
        ) == CredResolution::None,
        "release without baked values is missing",
    )?;
    check(
        resolve_source(
            true,
            CredPair::Present,
            CredPair::Present,
            CredPair::Present,
        ) == CredResolution::Env,
        "debug keeps env > file > baked",
    )?;

    Ok(())
}

/// Runs TelegramConfig::load() in child processes with fake env/files, so the
/// real std::env path is exercised without mutating this process or reading the
/// machine's real credentials.
fn config_child_checks() -> Result<(), Box<dyn Error>> {
    let dir = scratch_dir("child");
    write_config(&dir)?;
    let app_data = dir
        .parent()
        .ok_or("scratch dir must have a parent")?
        .to_path_buf();
    let exe = std::env::current_exe()?;

    let run = |mode: &str, env_id: Option<&str>, appdata: &Path| -> Result<(), Box<dyn Error>> {
        let mut command = Command::new(&exe);
        command
            .arg(CHILD_FLAG)
            .arg(mode)
            .env_remove("TG_API_ID")
            .env_remove("TG_API_HASH")
            .env("APPDATA", appdata)
            .env("LOCALAPPDATA", appdata)
            // Linux resolves the config dir from XDG, not APPDATA.
            .env("XDG_CONFIG_HOME", appdata);
        if let Some(id) = env_id {
            command.env("TG_API_ID", id);
            // Only the half mode intentionally leaves the hash unset.
            if mode != "half" {
                command.env("TG_API_HASH", FAKE_ENV_HASH);
            }
        }
        let status = command.status()?;
        check(status.success(), "config child process must pass")
    };

    run("env", Some(FAKE_ENV_ID), &app_data)?;
    run("file", None, &app_data)?;
    run("half", Some(FAKE_ENV_ID), &app_data)?;
    run("none", None, &scratch_dir("child-empty"))?;

    let _ = fs::remove_dir_all(app_data);
    Ok(())
}

/// Child side of config_child_checks: checks load() against the given mode.
fn config_child(mode: Option<&str>) -> Result<(), Box<dyn Error>> {
    let loaded = TelegramConfig::load();
    match mode {
        Some("env") => {
            let config = loaded?;
            check(
                format!("{}", config.api_id) == FAKE_ENV_ID && config.api_hash == FAKE_ENV_HASH,
                "load() must prefer TG_API_ID/TG_API_HASH",
            )?;
        }
        Some("file") => {
            let config = loaded?;
            check(
                config.api_id == FAKE_FILE_ID && config.api_hash == FAKE_FILE_HASH,
                "load() must fall back to telegram.json",
            )?;
        }
        Some("half") => match loaded {
            Err(TelegramError::Config(message)) if message.contains("both") => {}
            other => return Err(format!("half an env pair must fail, got {other:?}").into()),
        },
        // Depends on how this binary was built, not on the runtime env: a
        // release build has CHATZ_TG_* baked in, so "none" resolves the baked
        // pair; a developer build has nothing and must fail clearly. Never
        // print the baked values.
        Some("none") => {
            if has_baked_credentials() {
                let config = loaded?;
                check(
                    config.api_id > 0,
                    "baked builds must resolve the compile-time pair",
                )?;
            } else {
                match loaded {
                    Err(TelegramError::MissingCredentials) => {}
                    other => {
                        return Err(
                            format!("empty sources must fail clearly, got {other:?}").into()
                        );
                    }
                }
            }
        }
        other => return Err(format!("unknown config child mode: {other:?}").into()),
    }
    println!("auth_flow_smoke: config child {mode:?} OK");
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args();
    let _exe = args.next();
    let first = args.next();
    let second = args.next();
    if first.as_deref() == Some(CHILD_FLAG) {
        return config_child(second.as_deref());
    }

    // Item 9: the capability flag the UI gates reaction dispatch on.
    check(
        <TelegramProvider as ChatProvider>::SUPPORTS_REACTIONS,
        "Telegram carries the reaction capability",
    )?;

    let mut app = AppState::default();
    check(
        app.auth_state(Platform::Telegram) == AuthState::Disconnected,
        "telegram must start disconnected",
    )?;

    app.reduce(ProviderEvent::AuthChanged {
        platform: Platform::Telegram,
        state: AuthState::WaitingForPhone,
        detail: None,
        flow_id: None,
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
        flow_id: None,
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
    provider.send_text(&token, &RoomId::new("smoke-room"), "hello", None)?;
    match command_rx.try_recv()? {
        TelegramCommand::SendText { room, text, .. } => {
            check(room.as_str() == "smoke-room", "room id must round-trip")?;
            check(text == "hello", "text must round-trip")?;
        }
        other => return Err(format!("unexpected command: {other:?}").into()),
    }

    // T-26 Retry safety: dropping the UI's handle closes the command channel,
    // so `run` sees `commands.recv()` return None and its loop ends. A retry
    // that replaced the provider could otherwise leave two workers alive.
    drop(provider);
    check(
        command_rx.try_recv().is_err(),
        "dropping the provider must close the worker's command channel",
    )?;

    // Error retries from the phone screen; codes stay inert.
    let mut retry = AppState::default();
    retry.reduce(ProviderEvent::AuthChanged {
        platform: Platform::Telegram,
        state: AuthState::Error,
        detail: None,
        flow_id: None,
    });
    retry.reduce(AppAction::AuthInput {
        platform: Platform::Telegram,
        input: AuthInput::Phone(String::from("+15551234567")),
    });
    check(
        retry.auth_state(Platform::Telegram) == AuthState::WaitingForPhone,
        "phone must restart an errored flow",
    )?;

    // Credentials: env > file > baked, with fake values only.
    config_order_checks()?;
    config_child_checks()?;

    println!("auth_flow_smoke: OK");
    Ok(())
}
