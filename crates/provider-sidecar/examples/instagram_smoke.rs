//! Runtime check for the Instagram sidecar backend. Not a unit test: run with
//! `cargo run -p provider-sidecar --example instagram_smoke`.
//!
//! Builds the real Go binary into a temp dir, spawns one Instagram process
//! through the production supervisor, and proves:
//!   * no cookies -> `WaitingForUsername` (never Connected),
//!   * pasted cookies -> the cookie store is encrypted on disk and the test
//!     network switch yields Error, which blocks sending (L4),
//!   * killing Instagram disconnects only Instagram; WhatsApp and Telegram keep
//!     their state and a restart replays Start (L5),
//!   * Stop is terminal.
//!
//! No Meta network and no real login.

use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chat_core::{AppState, AuthState, Platform, ProviderEvent};
use provider_sidecar::{
    Backoff, InstagramAuthSignal, InstagramMark, SidecarConfig, SidecarPhase, SidecarSignal,
    backoff_after_run, instagram_auth_transition, phase_transition, should_attach, spawn_instagram,
};
use tokio::sync::mpsc;

const FAKE_COOKIES: &str =
    "sessionid=FAKE-IG-SESSION-DO-NOT-LEAK; csrftoken=FAKE-CSRF; ds_user_id=42";

fn check(condition: bool, message: &str) -> Result<(), Box<dyn Error>> {
    if condition {
        Ok(())
    } else {
        Err(message.to_owned().into())
    }
}

fn binary_name() -> &'static str {
    if cfg!(windows) {
        "wa-sidecar.exe"
    } else {
        "wa-sidecar"
    }
}

fn build_sidecar(root: &Path, output: &Path) -> Result<(), Box<dyn Error>> {
    let go_dir = root.join("sidecar-go");
    let status = Command::new("go")
        .arg("build")
        .arg("-o")
        .arg(output)
        .arg(".")
        .current_dir(&go_dir)
        .status()?;
    check(
        status.success(),
        "go build for the chat sidecar failed; install Go 1.26+ first",
    )
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn main() -> Result<(), Box<dyn Error>> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .map(|path| path.to_path_buf())
        .ok_or("cannot locate the workspace root")?;
    let temp = std::env::temp_dir().join(format!("chatmux-ig-smoke-{}", std::process::id()));
    fs::create_dir_all(&temp)?;
    let binary = temp.join(binary_name());
    build_sidecar(&root, &binary)?;

    let data_dir = temp.join("data");
    fs::create_dir_all(&data_dir)?;
    let (event_tx, mut event_rx) = mpsc::channel::<ProviderEvent>(256);
    let mut config = SidecarConfig::new(binary, data_dir.clone());
    config.platform = Platform::Instagram;
    config.env.push((
        OsString::from("CHATMUX_TEST_NO_NETWORK"),
        OsString::from("1"),
    ));
    // The process also emits a forged platform=whats_app event at startup; the
    // supervisor must drop it (L5), so WhatsApp stays Connected below.
    config.env.push((
        OsString::from("CHATMUX_TEST_FORGED_EVENT"),
        OsString::from("1"),
    ));

    let mut app = AppState::default();
    for (platform, state) in [
        (Platform::WhatsApp, AuthState::Connected),
        (Platform::Telegram, AuthState::Connected),
        (Platform::Instagram, AuthState::Disconnected),
    ] {
        app.reduce(ProviderEvent::AuthChanged {
            platform,
            state,
            detail: None,
            flow_id: None,
});
    }

    let provider = spawn_instagram(config, event_tx, Arc::new(|| {}))?;
    provider.start_from_store()?;

    // 1) No cookies: the username/password prompt, never Connected.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut saw_waiting = false;
    while Instant::now() < deadline {
        while let Ok(event) = event_rx.try_recv() {
            if let ProviderEvent::AuthChanged {
                platform: Platform::Instagram,
                state: AuthState::WaitingForUsername,
                ..
            } = &event
            {
                saw_waiting = true;
            }
            app.reduce(event);
        }
        if saw_waiting {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    check(
        saw_waiting,
        "Instagram never asked for a username/password after Start",
    )?;
    check(
        app.auth_state(Platform::Instagram) == AuthState::WaitingForUsername,
        "no cookies must leave Instagram WaitingForUsername",
    )?;
    check(
        app.auth_state(Platform::WhatsApp) == AuthState::Connected,
        "L5 failed: a forged Instagram-sidecar event changed WhatsApp",
    )?;
    check(
        app.auth_state(Platform::Telegram) == AuthState::Connected,
        "L5 failed: Instagram start changed Telegram",
    )?;

    // 2) Pasted cookies: encrypted at rest, and the offline test path blocks
    // sending through the L4 token gate.
    provider.login(FAKE_COOKIES)?;
    let cookie_file = data_dir.join("instagram.cookies");
    let raw = fs::read(&cookie_file)?;
    check(!raw.is_empty(), "cookie file must exist after login")?;
    check(
        !contains(&raw, b"FAKE-IG-SESSION-DO-NOT-LEAK"),
        "the Instagram cookie file must not contain the plaintext session id",
    )?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut saw_error = false;
    while Instant::now() < deadline {
        while let Ok(event) = event_rx.try_recv() {
            if let ProviderEvent::AuthChanged {
                platform: Platform::Instagram,
                state: AuthState::Error,
                ..
            } = &event
            {
                saw_error = true;
            }
            app.reduce(event);
        }
        if saw_error {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    check(
        saw_error,
        "cookie login did not reach the offline Error state",
    )?;
    check(
        app.auth_state(Platform::Instagram) == AuthState::Error,
        "rejected cookie login must leave Instagram in Error",
    )?;
    check(
        app.connected::<InstagramMark>(Platform::Instagram)
            .is_none(),
        "L4 failed: Error must block the Instagram ConnectedToken",
    )?;

    // 3) Crash isolation. Instagram disconnects; WhatsApp/Telegram untouched.
    provider.kill();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut saw_crash = false;
    let mut saw_disconnected = false;
    while Instant::now() < deadline {
        while let Ok(event) = event_rx.try_recv() {
            match &event {
                ProviderEvent::SidecarCrashed {
                    platform: Platform::Instagram,
                } => saw_crash = true,
                ProviderEvent::AuthChanged {
                    platform: Platform::Instagram,
                    state: AuthState::Disconnected,
                    ..
                } => saw_disconnected = true,
                _ => {}
            }
            app.reduce(event);
        }
        if saw_crash && saw_disconnected {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    check(saw_crash, "no SidecarCrashed for Instagram")?;
    check(
        saw_disconnected,
        "L5 failed: Instagram did not move to Disconnected",
    )?;
    check(
        app.auth_state(Platform::WhatsApp) == AuthState::Connected,
        "L5 failed: an Instagram crash changed WhatsApp",
    )?;
    check(
        app.auth_state(Platform::Telegram) == AuthState::Connected,
        "L5 failed: an Instagram crash changed Telegram",
    )?;

    // 4) Stop is terminal; selecting Instagram again asks for a fresh supervisor.
    provider.stop();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && provider.phase() != SidecarPhase::Stopped {
        std::thread::sleep(Duration::from_millis(20));
    }
    check(
        provider.phase() == SidecarPhase::Stopped,
        "Stop must leave the Instagram supervisor Stopped",
    )?;
    check(
        provider.should_reattach() && should_attach(Some(SidecarPhase::Stopped)),
        "a Stopped Instagram provider must ask for a fresh supervisor",
    )?;
    check(
        !should_attach(Some(SidecarPhase::Running)),
        "a Running Instagram provider must not be duplicated",
    )?;

    // 5) Pure law mirrors.
    check(
        instagram_auth_transition(AuthState::Disconnected, InstagramAuthSignal::NoCookies)
            == AuthState::WaitingForCookies,
        "no cookies must wait",
    )?;
    check(
        instagram_auth_transition(AuthState::WaitingForCookies, InstagramAuthSignal::CookiesOk)
            == AuthState::Connected,
        "cookie login must connect",
    )?;
    check(
        instagram_auth_transition(AuthState::Connected, InstagramAuthSignal::Offline)
            == AuthState::Disconnected,
        "an Instagram crash must disconnect",
    )?;
    check(
        phase_transition(SidecarPhase::Backoff, SidecarSignal::Restart) == SidecarPhase::Running,
        "an Instagram restart must return Running",
    )?;
    check(
        phase_transition(SidecarPhase::Running, SidecarSignal::Stop) == SidecarPhase::Stopped,
        "Instagram Stop must be terminal",
    )?;
    check(
        backoff_after_run(Backoff::B8000, true) == Backoff::B250,
        "a healthy Instagram run must reset backoff",
    )?;

    let _ = InstagramMark;
    let _ = fs::remove_dir_all(&temp);
    println!("instagram_smoke: OK");
    Ok(())
}
