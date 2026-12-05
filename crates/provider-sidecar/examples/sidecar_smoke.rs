//! Runtime check for the WhatsApp sidecar supervisor. Not a unit test: run with
//! `cargo run -p provider-sidecar --example sidecar_smoke`.
//!
//! Builds the real Go binary into a temp directory (never committed), spawns it
//! through the production lifecycle path, sends start/stop over NDJSON, kills
//! it, and asserts:
//!   * WhatsApp moves to Disconnected (L5 crash handling),
//!   * Telegram and Instagram keep their auth state (L5 isolation),
//!   * a > 1 MiB stdout line is dropped by the bounded reader without OOM.
//!
//! It needs no WhatsApp login and no network success.

use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chat_core::{AppState, AuthState, Platform, ProviderEvent};
use provider_sidecar::ipc::IpcReader;
use provider_sidecar::{SidecarConfig, WhatsAppMark, spawn};
use tokio::sync::mpsc;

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
        "go build for wa-sidecar failed; install Go 1.23+ first",
    )
}

fn main() -> Result<(), Box<dyn Error>> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .map(|path| path.to_path_buf())
        .ok_or("cannot locate the workspace root")?;
    let temp = std::env::temp_dir().join(format!("chatmux-sidecar-smoke-{}", std::process::id()));
    fs::create_dir_all(&temp)?;
    let binary = temp.join(binary_name());
    build_sidecar(&root, &binary)?;

    // 1) Real process: start/stop, kill, and require a WhatsApp-only disconnect.
    let mut app = AppState::default();
    for platform in [Platform::Telegram, Platform::Instagram, Platform::WhatsApp] {
        app.reduce(ProviderEvent::AuthChanged {
            platform,
            state: AuthState::Connected,
            detail: None,
        });
    }

    let data_dir = temp.join("data");
    fs::create_dir_all(&data_dir)?;
    let (event_tx, mut event_rx) = mpsc::channel::<ProviderEvent>(256);
    let mut config = SidecarConfig::new(binary.clone(), data_dir.clone());
    config.env.push((
        OsString::from("CHATMUX_TEST_OVERSIZED_STDOUT"),
        OsString::from("1"),
    ));
    let provider = spawn(config, event_tx, Arc::new(|| {}))?;
    provider.start(&data_dir)?;
    // Let the sidecar flush its oversized test line and process Start.
    std::thread::sleep(Duration::from_millis(500));
    provider.stop();
    provider.kill();

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut saw_disconnect = false;
    while Instant::now() < deadline {
        while let Ok(event) = event_rx.try_recv() {
            if let ProviderEvent::SidecarCrashed { platform } = &event
                && *platform == Platform::WhatsApp
            {
                saw_disconnect = true;
            }
            app.reduce(event);
        }
        if saw_disconnect && app.auth_state(Platform::WhatsApp) == AuthState::Disconnected {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    check(
        saw_disconnect,
        "supervisor never emitted SidecarCrashed for WhatsApp",
    )?;
    check(
        app.auth_state(Platform::WhatsApp) == AuthState::Disconnected,
        "L5 failed: WhatsApp must be Disconnected after the sidecar is killed",
    )?;
    check(
        app.auth_state(Platform::Telegram) == AuthState::Connected,
        "L5 failed: killing WhatsApp changed Telegram's auth state",
    )?;
    check(
        app.auth_state(Platform::Instagram) == AuthState::Connected,
        "L5 failed: killing WhatsApp changed Instagram's auth state",
    )?;
    check(
        provider.dropped_lines() > 0,
        "bounded reader did not drop the sidecar's oversized stdout line",
    )?;

    // 2) Reader-level hardening: one > 1 MiB line followed by a valid event.
    let mut stream = String::new();
    stream.push_str(&"x".repeat(provider_sidecar::ipc::MAX_IPC_LINE_BYTES + 1));
    stream.push('\n');
    stream.push_str(
        "{\"type\":\"auth_changed\",\"platform\":\"telegram\",\"state\":\"connected\"}\n",
    );
    let mut reader = IpcReader::new(Cursor::new(stream.into_bytes()));
    let event = reader
        .next_event()?
        .ok_or("reader stopped at the oversized line instead of skipping it")?;
    check(
        matches!(
            event,
            ProviderEvent::AuthChanged {
                platform: Platform::Telegram,
                state: AuthState::Connected,
                ..
            }
        ),
        "reader returned the wrong event after dropping the oversized line",
    )?;
    check(
        reader.dropped_lines() == 1,
        "reader must count exactly one dropped oversized line",
    )?;
    check(
        reader.next_event()?.is_none(),
        "reader must stop at EOF after the valid line",
    )?;

    let _ = WhatsAppMark;
    let _ = fs::remove_dir_all(&temp);
    println!("sidecar_smoke: OK");
    Ok(())
}
