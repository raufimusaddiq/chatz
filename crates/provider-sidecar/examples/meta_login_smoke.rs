//! Offline runtime check for Instagram/Messenger password login, 2FA, the
//! guided cookie fallback, and Messenger crash isolation.
//!
//! Run with `cargo run -p provider-sidecar --example meta_login_smoke`.
//! No Meta network is dialed: the Go sidecar's deterministic fake login backend
//! is selected with CHATMUX_TEST_FAKE_LOGIN, and CHATMUX_TEST_NO_NETWORK keeps
//! the real messagix client out of the path.

use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chat_core::{AppState, AuthState, Platform, ProviderEvent};
use provider_sidecar::{PlatformMark, SidecarConfig, SidecarPhase, cookies, spawn_for};
use tokio::sync::mpsc;

const PASSWORD: &str = "PW-SHOULD-NEVER-LEAK-42";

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
    let status = Command::new("go")
        .arg("build")
        .arg("-o")
        .arg(output)
        .arg(".")
        .current_dir(root.join("sidecar-go"))
        .status()?;
    check(status.success(), "go build failed; install Go 1.26+ first")
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn scan_dir(dir: &Path, needle: &[u8]) -> Result<bool, Box<dyn Error>> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            if scan_dir(&path, needle)? {
                return Ok(true);
            }
        } else if let Ok(bytes) = fs::read(&path)
            && contains(&bytes, needle)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn wait_for(
    rx: &mut mpsc::Receiver<ProviderEvent>,
    app: &mut AppState,
    timeout: Duration,
    mut wanted: impl FnMut(&ProviderEvent) -> bool,
) -> Result<bool, Box<dyn Error>> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        while let Ok(event) = rx.try_recv() {
            if wanted(&event) {
                app.reduce(event);
                return Ok(true);
            }
            app.reduce(event);
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    Ok(false)
}

fn is_state(platform: Platform, state: AuthState) -> impl FnMut(&ProviderEvent) -> bool {
    move |event| {
        matches!(
            event,
            ProviderEvent::AuthChanged {
                platform: actual,
                state: actual_state,
                ..
            } if *actual == platform && *actual_state == state
        )
    }
}

fn is_code_detail(platform: Platform, wanted: &'static str) -> impl FnMut(&ProviderEvent) -> bool {
    move |event| {
        matches!(
            event,
            ProviderEvent::AuthChanged {
                platform: actual,
                state: AuthState::WaitingForCode,
                detail: Some(detail),
                ..
            } if *actual == platform && detail == wanted
        )
    }
}

fn is_error_detail(platform: Platform, prefix: &'static str) -> impl FnMut(&ProviderEvent) -> bool {
    move |event| {
        matches!(
            event,
            ProviderEvent::AuthChanged {
                platform: actual,
                state: AuthState::Error,
                detail: Some(detail),
                ..
            } if *actual == platform && detail.starts_with(prefix)
        )
    }
}

fn cookie_header(platform: Platform) -> &'static str {
    if platform == Platform::Messenger {
        "xs=VALID; c_user=42; datr=DATR"
    } else {
        "sessionid=VALID; csrftoken=CSRF; ds_user_id=42"
    }
}

fn run_platform<M: PlatformMark>(
    platform: Platform,
    binary: &Path,
    base: &Path,
) -> Result<(), Box<dyn Error>> {
    let dir = base.join(platform.as_str());
    fs::create_dir_all(&dir)?;
    let log = base.join(format!("{}-stderr.log", platform.as_str()));
    let (tx, mut rx) = mpsc::channel::<ProviderEvent>(256);
    let mut config = SidecarConfig::new(binary.to_path_buf(), dir.clone());
    config.platform = platform;
    config.stderr_file = Some(log.clone());
    config.env.push((
        OsString::from("CHATMUX_TEST_NO_NETWORK"),
        OsString::from("1"),
    ));
    config.env.push((
        OsString::from("CHATMUX_TEST_FAKE_LOGIN"),
        OsString::from("1"),
    ));
    let provider = spawn_for::<M>(config, tx, Arc::new(|| {}))?;
    provider.start_from_store()?;
    let mut app = AppState::default();

    // No stored cookies: explicit username/password prompt.
    check(
        wait_for(
            &mut rx,
            &mut app,
            Duration::from_secs(20),
            is_state(platform, AuthState::WaitingForUsername),
        )?,
        "start did not ask for a username/password",
    )?;
    check(
        app.auth_state(platform) == AuthState::WaitingForUsername,
        "no cookies must not connect",
    )?;

    // Double submit: the provider and the sidecar must accept exactly one.
    provider.login_start("totp", PASSWORD)?;
    provider.login_start("totp", PASSWORD)?;
    let mut submits = 0_u32;
    check(
        wait_for(&mut rx, &mut app, Duration::from_secs(20), |event| {
            if matches!(
                event,
                ProviderEvent::AuthChanged {
                    platform: actual,
                    state: AuthState::Submitting,
                    ..
                } if *actual == platform
            ) {
                submits = submits.saturating_add(1);
            }
            matches!(
                event,
                ProviderEvent::AuthChanged {
                    platform: actual,
                    state: AuthState::WaitingForCode,
                    ..
                } if *actual == platform
            )
        })?,
        "the first submitted login did not reach the challenge",
    )?;
    check(submits == 1, "a double submit reached the sidecar twice")?;
    provider.login_code("123456")?;
    check(
        wait_for(
            &mut rx,
            &mut app,
            Duration::from_secs(20),
            is_state(platform, AuthState::Connected),
        )?,
        "the double-submit flow did not finish",
    )?;

    // Approve-on-another-device: the sidecar polls; no code is entered.
    provider.login_start("approve", PASSWORD)?;
    check(
        wait_for(
            &mut rx,
            &mut app,
            Duration::from_secs(20),
            is_code_detail(platform, "challenge:approve"),
        )?,
        "approve-on-another-device was not requested",
    )?;
    check(
        wait_for(
            &mut rx,
            &mut app,
            Duration::from_secs(20),
            is_state(platform, AuthState::Connected),
        )?,
        "approve-on-another-device did not finish",
    )?;

    // Success: a fresh cookie set is persisted encrypted, then Connected.
    provider.login_start("ok", PASSWORD)?;
    check(
        wait_for(
            &mut rx,
            &mut app,
            Duration::from_secs(20),
            is_state(platform, AuthState::Connected),
        )?,
        "password success did not connect",
    )?;
    let cookie_file = dir.join(format!("{}.cookies", platform.as_str()));
    let raw = fs::read(&cookie_file)?;
    check(!raw.is_empty(), "cookie file must exist after login")?;
    check(
        !contains(&raw, PASSWORD.as_bytes()),
        "the cookie file must never contain the password",
    )?;

    // TOTP: the first wrong code fails; a fresh explicit attempt can succeed.
    provider.login_start("totp", PASSWORD)?;
    check(
        wait_for(&mut rx, &mut app, Duration::from_secs(20), |event| {
            matches!(
                event,
                ProviderEvent::AuthChanged {
                    platform: actual,
                    state: AuthState::WaitingForCode,
                    ..
                } if *actual == platform
            )
        })?,
        "TOTP challenge was not requested",
    )?;
    provider.login_code("000000")?;
    check(
        wait_for(
            &mut rx,
            &mut app,
            Duration::from_secs(20),
            is_error_detail(platform, "bad_credentials"),
        )?,
        "a wrong code must fail without a silent retry",
    )?;
    provider.login_start("totp", PASSWORD)?;
    check(
        wait_for(
            &mut rx,
            &mut app,
            Duration::from_secs(20),
            is_state(platform, AuthState::WaitingForCode),
        )?,
        "second TOTP attempt did not ask for a code",
    )?;
    provider.login_code("123456")?;
    check(
        wait_for(
            &mut rx,
            &mut app,
            Duration::from_secs(20),
            is_state(platform, AuthState::Connected),
        )?,
        "a valid TOTP code did not connect",
    )?;

    // Supersede a polling approve flow with a cookie Start. The abandoned
    // flow must not overwrite the pasted cookies or connect later.
    provider.login_start("approve", PASSWORD)?;
    check(
        wait_for(
            &mut rx,
            &mut app,
            Duration::from_secs(20),
            is_code_detail(platform, "challenge:approve"),
        )?,
        "supersede setup did not start the approve poll",
    )?;
    provider.login_cookies(cookie_header(platform))?;
    check(
        wait_for(
            &mut rx,
            &mut app,
            Duration::from_secs(20),
            is_state(platform, AuthState::Connected),
        )?,
        "the cookie supersede did not connect",
    )?;
    std::thread::sleep(Duration::from_millis(700));
    let stored = cookies::load_cookies(&cookie_file, platform)?.unwrap_or_default();
    check(
        stored.contains("VALID") && !stored.contains("FAKE-IG-SESSION"),
        "a superseded login overwrote the pasted cookies",
    )?;

    // Unsupported checkpoint -> Error(unsupported), then cookie fallback.
    provider.login_start("unsupported", PASSWORD)?;
    check(
        wait_for(
            &mut rx,
            &mut app,
            Duration::from_secs(20),
            is_error_detail(platform, "unsupported"),
        )?,
        "an unsupported checkpoint must fail loudly",
    )?;
    provider.login_cookies(cookie_header(platform))?;
    check(
        wait_for(
            &mut rx,
            &mut app,
            Duration::from_secs(20),
            is_state(platform, AuthState::Connected),
        )?,
        "the cookie fallback did not connect",
    )?;

    // Rate limit -> Error(rate_limited), no automatic retry.
    provider.login_start("rate", PASSWORD)?;
    check(
        wait_for(
            &mut rx,
            &mut app,
            Duration::from_secs(20),
            is_error_detail(platform, "rate_limited"),
        )?,
        "a 429 must surface as rate_limited",
    )?;
    std::thread::sleep(Duration::from_millis(500));
    check(
        app.auth_state(platform) == AuthState::Error,
        "rate_limited must not auto-retry into Connected",
    )?;

    // Wrong password -> Error(bad_credentials), no automatic retry.
    provider.login_start("bad", PASSWORD)?;
    check(
        wait_for(
            &mut rx,
            &mut app,
            Duration::from_secs(20),
            is_error_detail(platform, "bad_credentials"),
        )?,
        "a wrong password must surface bad_credentials",
    )?;
    std::thread::sleep(Duration::from_millis(500));
    check(
        app.auth_state(platform) == AuthState::Error,
        "bad_credentials must not auto-retry",
    )?;

    provider.stop();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && provider.phase() != SidecarPhase::Stopped {
        std::thread::sleep(Duration::from_millis(20));
    }

    // The password must not appear in the encrypted state dir or stderr.
    check(
        !scan_dir(&dir, PASSWORD.as_bytes())?,
        "the password leaked into a stored file",
    )?;
    if log.is_file() {
        check(
            !contains(&fs::read(&log)?, PASSWORD.as_bytes()),
            "the password leaked into the sidecar log",
        )?;
    }
    Ok(())
}

fn messenger_crash_leaves_others(binary: &Path, base: &Path) -> Result<(), Box<dyn Error>> {
    let dir = base.join("messenger-crash");
    fs::create_dir_all(&dir)?;
    let (tx, mut rx) = mpsc::channel::<ProviderEvent>(256);
    let mut config = SidecarConfig::new(binary.to_path_buf(), dir);
    config.platform = Platform::Messenger;
    config.env.push((
        OsString::from("CHATMUX_TEST_NO_NETWORK"),
        OsString::from("1"),
    ));
    let provider = spawn_for::<provider_sidecar::MessengerMark>(config, tx, Arc::new(|| {}))?;
    provider.start_from_store()?;

    let mut app = AppState::default();
    for platform in [Platform::WhatsApp, Platform::Instagram, Platform::Messenger] {
        app.reduce(ProviderEvent::AuthChanged {
            platform,
            state: AuthState::Connected,
            detail: None,
            flow_id: None,
        });
    }
    // The start event asks for credentials; seed Connected after it so the
    // crash starts from a connected slot.
    check(
        wait_for(
            &mut rx,
            &mut app,
            Duration::from_secs(20),
            is_state(Platform::Messenger, AuthState::WaitingForUsername),
        )?,
        "Messenger did not start",
    )?;
    for platform in [Platform::WhatsApp, Platform::Instagram, Platform::Messenger] {
        app.reduce(ProviderEvent::AuthChanged {
            platform,
            state: AuthState::Connected,
            detail: None,
            flow_id: None,
        });
    }
    provider.kill();
    check(
        wait_for(&mut rx, &mut app, Duration::from_secs(20), |event| {
            matches!(
                event,
                ProviderEvent::SidecarCrashed {
                    platform: Platform::Messenger
                }
            )
        })?,
        "a Messenger crash did not emit SidecarCrashed",
    )?;
    check(
        app.auth_state(Platform::Messenger) == AuthState::Disconnected,
        "a Messenger crash must disconnect Messenger",
    )?;
    check(
        app.auth_state(Platform::WhatsApp) == AuthState::Connected,
        "a Messenger crash changed WhatsApp",
    )?;
    check(
        app.auth_state(Platform::Instagram) == AuthState::Connected,
        "a Messenger crash changed Instagram",
    )?;
    provider.stop();
    Ok(())
}

fn timeout_flow<M: PlatformMark>(
    platform: Platform,
    binary: &Path,
    base: &Path,
) -> Result<(), Box<dyn Error>> {
    let dir = base.join(format!("{}-timeout", platform.as_str()));
    fs::create_dir_all(&dir)?;
    let (tx, mut rx) = mpsc::channel::<ProviderEvent>(256);
    let mut config = SidecarConfig::new(binary.to_path_buf(), dir);
    config.platform = platform;
    config.env.push((
        OsString::from("CHATMUX_TEST_NO_NETWORK"),
        OsString::from("1"),
    ));
    config.env.push((
        OsString::from("CHATMUX_TEST_FAKE_LOGIN"),
        OsString::from("1"),
    ));
    config.env.push((
        OsString::from("CHATMUX_TEST_LOGIN_TIMEOUT_MS"),
        OsString::from("200"),
    ));
    let provider = spawn_for::<M>(config, tx, Arc::new(|| {}))?;
    provider.start_from_store()?;
    let mut app = AppState::default();
    check(
        wait_for(
            &mut rx,
            &mut app,
            Duration::from_secs(10),
            is_state(platform, AuthState::WaitingForUsername),
        )?,
        "timeout flow did not start",
    )?;
    provider.login_start("approve", PASSWORD)?;
    check(
        wait_for(
            &mut rx,
            &mut app,
            Duration::from_secs(10),
            is_error_detail(platform, "timeout"),
        )?,
        "approve poll did not time out",
    )?;
    check(
        app.auth_state(platform) == AuthState::Error,
        "a timed-out approve poll must fail, not connect",
    )?;
    provider.stop();
    Ok(())
}

fn cookie_parsing() -> Result<(), Box<dyn Error>> {
    let ig = Platform::Instagram;
    let ms = Platform::Messenger;
    let header = cookies::parse_cookie_input(ig, "sessionid=A; csrftoken=B; ds_user_id=1")?;
    check(
        header.contains("sessionid=A") && header.contains("csrftoken=B"),
        "Cookie header did not parse",
    )?;
    check(
        cookies::parse_cookie_input(ig, "Cookie: sessionid=A; csrftoken=B; ds_user_id=1")?
            .contains("sessionid=A"),
        "a whole `Cookie:` header did not parse",
    )?;
    let txt = ".instagram.com\tTRUE\t/\tTRUE\t0\tsessionid\tA\n.instagram.com\tTRUE\t/\tTRUE\t0\tcsrftoken\tB\n.instagram.com\tTRUE\t/\tTRUE\t0\tds_user_id\t1\n";
    check(
        cookies::parse_cookie_input(ig, txt)?.contains("sessionid=A"),
        "cookies.txt did not parse",
    )?;
    let json = r#"{"sessionid":"A","csrftoken":"B","ds_user_id":"1"}"#;
    check(
        cookies::parse_cookie_input(ig, json)?.contains("ds_user_id=1"),
        "JSON export did not parse",
    )?;
    let curl = "curl 'https://www.instagram.com/graphql' -H 'cookie: sessionid=A; csrftoken=B; ds_user_id=1'";
    check(
        cookies::parse_cookie_input(ig, curl)?.contains("sessionid=A"),
        "cURL did not parse",
    )?;
    check(
        cookies::parse_cookie_input(ig, "sessionid=A; csrftoken=B").is_err(),
        "Instagram must reject a missing ds_user_id",
    )?;
    let fb = "xs=A; c_user=1; datr=B";
    check(
        cookies::parse_cookie_input(ms, fb)?.contains("xs=A"),
        "Messenger Cookie header did not parse",
    )?;
    check(
        cookies::parse_cookie_input(ms, "xs=A; c_user=1").is_err(),
        "Messenger must reject a missing datr",
    )?;
    let huge = format!("sessionid={}", "a".repeat(70 * 1024));
    check(
        cookies::parse_cookie_input(ig, &huge).is_err(),
        "a 70 KiB cookie paste must be rejected",
    )?;
    check(
        !provider_sidecar::flow_event_allowed(Some("old"), Some("new")),
        "a stale flow event must be dropped",
    )?;
    check(
        provider_sidecar::flow_event_allowed(Some("same"), Some("same")),
        "the current flow event must be accepted",
    )?;
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .map(Path::to_path_buf)
        .ok_or("cannot locate the workspace root")?;
    let temp = std::env::temp_dir().join(format!("chatmux-meta-smoke-{}", std::process::id()));
    fs::create_dir_all(&temp)?;
    let binary = temp.join(binary_name());
    build_sidecar(&root, &binary)?;

    run_platform::<provider_sidecar::InstagramMark>(Platform::Instagram, &binary, &temp)?;
    run_platform::<provider_sidecar::MessengerMark>(Platform::Messenger, &binary, &temp)?;
    messenger_crash_leaves_others(&binary, &temp)?;
    timeout_flow::<provider_sidecar::InstagramMark>(Platform::Instagram, &binary, &temp)?;
    timeout_flow::<provider_sidecar::MessengerMark>(Platform::Messenger, &binary, &temp)?;
    cookie_parsing()?;
    check(
        !provider_sidecar::meta_retry_allowed(10, 20),
        "a cooldown must block early retries",
    )?;
    check(
        provider_sidecar::meta_retry_allowed(20, 20),
        "a cooldown must allow retries at the deadline",
    )?;

    let _ = fs::remove_dir_all(&temp);
    println!("meta_login_smoke: OK");
    Ok(())
}
