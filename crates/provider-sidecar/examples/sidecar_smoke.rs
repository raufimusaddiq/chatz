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

use std::collections::BTreeMap;
use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chat_core::{
    AppAction, AppState, AuthState, ChatProvider, HistoryShift, MessageContent, MessageId,
    Platform, ProviderEvent, RoomId, Store, SyncPhase, UnifiedMessage, is_live_message,
    whatsapp_history_missing,
};
use provider_sidecar::ipc::IpcReader;
use provider_sidecar::{
    Backoff, InstagramMark, MessengerMark, SidecarConfig, SidecarPhase, SidecarSignal,
    WhatsAppAuthSignal, WhatsAppMark, backoff_after_run, phase_transition, should_attach, spawn,
    whatsapp_auth_transition,
};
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
        "go build for wa-sidecar failed; install Go 1.26+ first",
    )
}

/// T-24: the offline HistorySync fixture must produce human room titles and
/// sender labels, persist every message, leave unread at zero (the app-ui
/// watermark path), and report Connecting -> Syncing -> UpToDate.
fn check_history_sync(
    app: &AppState,
    rooms: &BTreeMap<String, String>,
    messages: &[UnifiedMessage],
    phases: &[SyncPhase],
    temp: &Path,
) -> Result<(), Box<dyn Error>> {
    let group_id = "120363000000000001@g.us";
    let dm_id = "15550002222@s.whatsapp.net";
    check(
        rooms.get(group_id).map(String::as_str) == Some("Team Lunch"),
        &format!(
            "history group room title is not the group subject: {:?}",
            rooms.get(group_id)
        ),
    )?;
    check(
        rooms.get(dm_id).map(String::as_str) == Some("Bob Brown"),
        "history DM room title is not the contact's full name",
    )?;
    for (id, name) in rooms {
        check(
            !name.contains('@') && name != id,
            "history room title is a raw JID",
        )?;
    }

    let group = messages
        .iter()
        .find(|message| message.id().as_str() == "hist-group-1")
        .ok_or("history group message missing")?;
    let dm = messages
        .iter()
        .find(|message| message.id().as_str() == "hist-dm-1")
        .ok_or("history DM message missing")?;
    check(
        group.sender_name() == Some("Alice Adams"),
        "group sender label is not the participant's contact name",
    )?;
    check(
        dm.sender_name() == Some("Bob Brown"),
        "DM sender label is not the contact's full name",
    )?;
    check(
        matches!(
            group.content(),
            MessageContent::Text(text) if text == "Hello from group history"
        ),
        "history group message body changed",
    )?;

    // The app-ui treats a timestamp before the live watermark as history: it
    // upserts to SQLite but never reduces it as a new arrival.
    let watermark = i64::MAX;
    let store = Store::open(temp.join("history.sqlite"))?;
    let mut history_state = AppState::default();
    history_state.reduce(ProviderEvent::AuthChanged {
        platform: Platform::WhatsApp,
        state: AuthState::Connected,
        detail: None,
        flow_id: None,
    });
    for message in messages {
        check(
            !is_live_message(message.timestamp(), watermark, false),
            "history message was classified live",
        )?;
        check(
            store.upsert_message(message)?,
            "history message was not a new SQLite row",
        )?;
    }
    let group_room = RoomId::new(group_id);
    let dm_room = RoomId::new(dm_id);
    check(
        history_state.unread_count(Platform::WhatsApp, &group_room) == 0
            && history_state.unread_count(Platform::WhatsApp, &dm_room) == 0,
        "history sync bumped unread",
    )?;
    // Paging the stored rows in is still history: unread stays at zero.
    for room in [group_room.clone(), dm_room.clone()] {
        let page = store.page_before(Platform::WhatsApp, &room, None, 50)?;
        history_state.reduce(AppAction::HistoryLoaded {
            platform: Platform::WhatsApp,
            room_id: room,
            messages: page,
            shift: HistoryShift::JumpToLatest,
            at_latest: true,
        });
    }
    check(
        history_state.unread_count(Platform::WhatsApp, &group_room) == 0
            && history_state.unread_count(Platform::WhatsApp, &dm_room) == 0,
        "paging history rows in bumped unread",
    )?;

    let position = |target: SyncPhase| phases.iter().position(|phase| *phase == target);
    check(
        position(SyncPhase::Connecting).is_some()
            && position(SyncPhase::Syncing).is_some()
            && position(SyncPhase::UpToDate).is_some(),
        "history sync did not emit Connecting -> Syncing -> UpToDate",
    )?;
    check(
        position(SyncPhase::Connecting) < position(SyncPhase::Syncing)
            && position(SyncPhase::Syncing) < position(SyncPhase::UpToDate),
        "history sync phases were out of order",
    )?;
    let sync = app
        .sync_state(Platform::WhatsApp)
        .ok_or("no WhatsApp sync state after history sync")?;
    check(
        sync.phase() == SyncPhase::UpToDate
            && sync.done() == 100
            && sync.total() == Some(100),
        "sync state did not settle at UpToDate 100/100",
    )?;
    Ok(())
}

/// Spawns one test sidecar, records its WhatsApp SyncProgress phases, and
/// waits until `want` appears. Used for the quiet-completion and no-history
/// watchdog checks.
fn collect_sync_phases(
    binary: &Path,
    data_dir: &Path,
    env: &[(&str, &str)],
    until: Option<SyncPhase>,
    window: Duration,
) -> Result<Vec<SyncPhase>, Box<dyn Error>> {
    fs::create_dir_all(data_dir)?;
    let (event_tx, mut event_rx) = mpsc::channel::<ProviderEvent>(256);
    let mut config = SidecarConfig::new(binary.to_path_buf(), data_dir.to_path_buf());
    config.env.push((
        OsString::from("CHATMUX_TEST_NO_NETWORK"),
        OsString::from("1"),
    ));
    for (key, value) in env {
        config.env.push((OsString::from(*key), OsString::from(*value)));
    }
    let provider = spawn(config, event_tx, Arc::new(|| {}))?;
    provider.start(data_dir)?;

    let deadline = Instant::now() + window;
    let mut phases = Vec::new();
    let mut seen = false;
    while Instant::now() < deadline {
        while let Ok(event) = event_rx.try_recv() {
            if let ProviderEvent::SyncProgress {
                platform: Platform::WhatsApp,
                phase,
                ..
            } = event
            {
                phases.push(phase);
                if until.is_some_and(|target| phase == target) {
                    seen = true;
                }
            }
        }
        if seen {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    provider.stop();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && provider.phase() != SidecarPhase::Stopped {
        std::thread::sleep(Duration::from_millis(20));
    }
    if let Some(want) = until {
        check(seen, &format!("sync watchdog never reached {want:?}"))?;
    }
    Ok(phases)
}

/// Terminate a session mid-Syncing through the crash path. `emit_crash` must
/// stop the history watchdog before it sends SidecarCrashed, so no stale
/// UpToDate/Error can arrive for the dead session.
fn terminate_mid_sync_has_no_stale_progress(
    binary: &Path,
    data_dir: &Path,
    env: &[(&str, &str)],
    quiet: Duration,
) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(data_dir)?;
    let (event_tx, mut event_rx) = mpsc::channel::<ProviderEvent>(256);
    let mut config = SidecarConfig::new(binary.to_path_buf(), data_dir.to_path_buf());
    config.env.push((
        OsString::from("CHATMUX_TEST_NO_NETWORK"),
        OsString::from("1"),
    ));
    for (key, value) in env {
        config.env.push((OsString::from(*key), OsString::from(*value)));
    }
    let provider = spawn(config, event_tx, Arc::new(|| {}))?;
    provider.start(data_dir)?;

    // Wait for the fixture to be mid-sync (Syncing, no UpToDate).
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut saw_syncing = false;
    while Instant::now() < deadline && !saw_syncing {
        while let Ok(event) = event_rx.try_recv() {
            if let ProviderEvent::SyncProgress {
                phase: SyncPhase::Syncing,
                ..
            } = event
            {
                saw_syncing = true;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    check(saw_syncing, "terminate-mid-sync test never reached Syncing")?;

    // Stop is terminal, so the stale timer cannot be confused with a restart.
    provider.stop();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut crashed = false;
    while Instant::now() < deadline && !crashed {
        while let Ok(event) = event_rx.try_recv() {
            if let ProviderEvent::SidecarCrashed { .. } = event {
                crashed = true;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    check(crashed, "terminating mid-sync never emitted SidecarCrashed")?;

    // A buggy watchdog fires `quiet` after the last chunk. The supervisor is
    // Stopped, so anything in this window is stale.
    let stale_deadline = Instant::now() + quiet + Duration::from_millis(200);
    let mut stale: Option<SyncPhase> = None;
    while Instant::now() < stale_deadline {
        while let Ok(event) = event_rx.try_recv() {
            if let ProviderEvent::SyncProgress { phase, .. } = event {
                stale = Some(phase);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    check(
        stale.is_none(),
        &format!("stale SyncProgress after crash: {stale:?}"),
    )?;
    check(
        provider.phase() == SidecarPhase::Stopped,
        "terminate mid-sync did not reach Stopped",
    )?;
    Ok(())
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

    // T-33: log redaction never echoes a full phone or a token. The live log
    // line keeps the last two digits only.
    let line = provider_sidecar::logs::redact_log_line(
        "secret abcdef0123456789abcdef0123456789 phone +62 812-3456-7890 body: secret message",
    );
    check(
        !line.contains("81234567890") && line.contains("+***90"),
        "log redaction leaked a full phone number",
    )?;
    let token_line =
        provider_sidecar::logs::redact_log_line("token abcdef0123456789abcdef0123456789");
    check(
        !token_line.contains("abcdef0123456789abcdef"),
        "log redaction leaked a token",
    )?;
    let jid_line = provider_sidecar::logs::redact_log_line(
        "participants: 5511999999999@s.whatsapp.net, 120363000000000001@g.us, 998877665544332@lid",
    );
    check(
        !jid_line.contains("5511999999999")
            && !jid_line.contains("120363000000000001")
            && !jid_line.contains("998877665544332")
            && jid_line.contains("***@s.whatsapp.net")
            && jid_line.contains("***@g.us")
            && jid_line.contains("***@lid")
            && jid_line.contains("participants:"),
        "log redaction leaked a JID user part or dropped the list",
    )?;
    // The real whatsmeow pairing URL: everything after '#' is masked.
    let wa_line = provider_sidecar::logs::redact_log_line(
        "pair link https://wa.me/settings/linked_devices#2@AbCdEfGhIjKl,noise,identity,adv,client",
    );
    check(
        !wa_line.contains("AbCdEfGhIjKl")
            && !wa_line.contains("identity")
            && wa_line.contains("https://wa.me/settings/linked_devices"),
        "log redaction leaked the wa.me pairing URL ref",
    )?;
    for (label, input) in [
        (
            "ref=",
            "ref=2@AbCdEfGhIjKlMnOp,noise,identity,adv",
        ),
        (
            "paren",
            "(2@AbCdEfGhIjKlMnOp,noise,identity,adv)",
        ),
        (
            "unicode",
            "\u{2192}2@AbCdEfGhIjKlMnOp,noise,identity,adv",
        ),
    ] {
        let masked = provider_sidecar::logs::redact_log_line(input);
        check(
            !masked.contains("AbCdEfGhIjKl"),
            &format!("log redaction leaked a {label} pairing ref"),
        )?;
    }
    // Versionless base64 segments are caught by entropy alone.
    let versionless = provider_sidecar::logs::redact_log_line(
        "AbCdEfGhIjKlMnOp0123,QrStUvWxYz012345,zyxwvutsrq09876543",
    );
    check(
        !versionless.contains("AbCdEfGhIjKlMnOp")
            && !versionless.contains("QrStUvWxYz")
            && !versionless.contains("zyxwvutsrq0987"),
        "log redaction leaked a versionless base64 run",
    )?;
    // AuthChanged(waiting_for_qr) keeps the code in memory but never in a log.
    let auth_log = temp.join("auth-redaction.log");
    provider_sidecar::logs::log_event(
        &auth_log,
        &ProviderEvent::AuthChanged {
            platform: Platform::WhatsApp,
            state: AuthState::WaitingForQr,
            detail: Some(String::from(
                "2@AbCdEfGhIjKlMnOpQrSt,0123456789,zyxwvutsrq",
            )),
            flow_id: None,
        },
    );
    let written = fs::read_to_string(&auth_log)?;
    check(
        !written.contains("AbCdEfGh")
            && !written.contains("0123456789")
            && !written.contains("zyxwvutsrq")
            && written.contains("WaitingForQr"),
        "auth log kept a pairing QR detail",
    )?;
    // A linked device with almost no rows is missing history; rows or an
    // observed chunk clear it.
    check(
        whatsapp_history_missing(true, false, 29)
            && !whatsapp_history_missing(true, true, 29)
            && !whatsapp_history_missing(true, false, 500)
            && !whatsapp_history_missing(false, false, 0),
        "missed-history state did not match the law",
    )?;
    // Item 9: the reaction capability is per platform — whatsmeow yes,
    // messagix (Instagram/Messenger) no. The UI gates dispatch on these.
    check(
        <provider_sidecar::SidecarProvider<WhatsAppMark> as ChatProvider>::SUPPORTS_REACTIONS,
        "the WhatsApp sidecar carries the reaction capability",
    )?;
    check(
        !<provider_sidecar::SidecarProvider<InstagramMark> as ChatProvider>::SUPPORTS_REACTIONS,
        "the Instagram sidecar has no reaction primitive",
    )?;
    check(
        !<provider_sidecar::SidecarProvider<MessengerMark> as ChatProvider>::SUPPORTS_REACTIONS,
        "the Messenger sidecar has no reaction primitive",
    )?;
    // The wire shape the Go sidecar parses (cmd + reaction fields).
    let wire = serde_json::to_string(&chat_core::SidecarCommand::SetReaction {
        room_id: RoomId::new("1234@s.whatsapp.net"),
        message_id: MessageId::new("ABC"),
        sender: Some(RoomId::new("5678@s.whatsapp.net")),
        emoji: String::from("\u{1f44d}"),
        present: true,
    })?;
    check(
        wire.contains("\"cmd\":\"set_reaction\"")
            && wire.contains("\"emoji\":\"\u{1f44d}\"")
            && wire.contains("\"present\":true")
            && wire.contains("\"sender\":\"5678@s.whatsapp.net\""),
        &format!("the SetReaction wire shape drifted: {wire}"),
    )?;

    // 1) Real process: start, kill, require a crash followed by a restart that
    // replays Start and returns WhatsApp to a live auth state.
    let mut app = AppState::default();
    for platform in [Platform::Telegram, Platform::Instagram, Platform::WhatsApp] {
        app.reduce(ProviderEvent::AuthChanged {
            platform,
            state: AuthState::Connected,
            detail: None,
            flow_id: None,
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
    config.env.push((
        OsString::from("CHATMUX_TEST_NO_NETWORK"),
        OsString::from("1"),
    ));
    // T-24: drive a real HistorySync proto through the production handler.
    let fixture = root
        .join("sidecar-go")
        .join("testdata")
        .join("history_sync.json");
    config.env.push((
        OsString::from("CHATMUX_TEST_HISTORY_FIXTURE"),
        fixture.into_os_string(),
    ));
    // T-33: an ON_DEMAND chunk through the production handler settles a pending
    // fetch exactly once.
    let on_demand = root
        .join("sidecar-go")
        .join("testdata")
        .join("history_sync_on_demand.json");
    config.env.push((
        OsString::from("CHATMUX_TEST_ON_DEMAND_FIXTURE"),
        on_demand.into_os_string(),
    ));
    // This fixture models a fresh pairing, so the core accepts its progress.
    config.env.push((
        OsString::from("CHATMUX_TEST_FAKE_CONNECTED"),
        OsString::from("pair_success"),
    ));
    let provider = spawn(config, event_tx, Arc::new(|| {}))?;
    provider.start(&data_dir)?;

    // First run must process Start, emit an auth state, replay the fixture and
    // finish its history sync.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut started = false;
    let mut synced_up = false;
    let mut history_rooms: BTreeMap<String, String> = BTreeMap::new();
    let mut history_messages: Vec<UnifiedMessage> = Vec::new();
    let mut sync_phases: Vec<SyncPhase> = Vec::new();
    let mut on_demand_rows: Option<u32> = None;
    while Instant::now() < deadline {
        while let Ok(event) = event_rx.try_recv() {
            match &event {
                ProviderEvent::HistoryFetchDone {
                    platform: Platform::WhatsApp,
                    room_id,
                    rows,
                } if room_id.as_str() == "15550003333@s.whatsapp.net" => {
                    on_demand_rows = Some(*rows);
                }
                ProviderEvent::AuthChanged {
                    platform: Platform::WhatsApp,
                    state: AuthState::WaitingForQr | AuthState::Connected,
                    ..
                } => {
                    started = true;
                }
                ProviderEvent::RoomUpserted { room } if room.platform == Platform::WhatsApp => {
                    history_rooms.insert(room.id.as_str().to_owned(), room.name.clone());
                }
                ProviderEvent::MessageReceived { message }
                    if message.platform() == Platform::WhatsApp =>
                {
                    history_messages.push(message.clone());
                }
                ProviderEvent::SyncProgress {
                    platform: Platform::WhatsApp,
                    phase,
                    ..
                } => {
                    if *phase == SyncPhase::UpToDate {
                        synced_up = true;
                    }
                    sync_phases.push(*phase);
                }
                _ => {}
            }
            app.reduce(event);
        }
        if started && synced_up && history_rooms.len() >= 3 && on_demand_rows == Some(2) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    check(
        started,
        "sidecar never emitted its initial auth state after Start",
    )?;
    check(synced_up, "sidecar never finished the fixture history sync")?;
    check_history_sync(&app, &history_rooms, &history_messages, &sync_phases, &temp)?;
    check(
        on_demand_rows == Some(2),
        "ON_DEMAND HistorySync did not settle the pending fetch with its rows",
    )?;
    check(
        history_messages
            .iter()
            .any(|message| message.id().as_str() == "ondemand-dm-1"),
        "ON_DEMAND history messages did not flow through the production handler",
    )?;

    // T-33: fetch_history always settles, even when no request can be sent.
    provider.fetch_history(RoomId::new("15550002222@s.whatsapp.net"), None, 50)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut fetch_settled = false;
    while Instant::now() < deadline && !fetch_settled {
        while let Ok(event) = event_rx.try_recv() {
            if let ProviderEvent::HistoryFetchDone {
                platform: Platform::WhatsApp,
                room_id,
                ..
            } = &event
                && room_id.as_str() == "15550002222@s.whatsapp.net"
            {
                fetch_settled = true;
            }
            app.reduce(event);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    check(
        fetch_settled,
        "fetch_history never emitted history_fetch_done",
    )?;

    // Kill without Stop: crash -> Disconnected -> backoff -> replay Start ->
    // WaitingForQr (or Connected for a restored session).
    provider.kill();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut saw_crash = false;
    let mut saw_disconnected = false;
    let mut restarted_auth = false;
    while Instant::now() < deadline {
        while let Ok(event) = event_rx.try_recv() {
            match &event {
                ProviderEvent::SidecarCrashed { platform } if *platform == Platform::WhatsApp => {
                    saw_crash = true;
                }
                ProviderEvent::AuthChanged {
                    platform: Platform::WhatsApp,
                    state: AuthState::Disconnected,
                    ..
                } => {
                    saw_disconnected = true;
                }
                ProviderEvent::AuthChanged {
                    platform: Platform::WhatsApp,
                    state,
                    ..
                } if saw_crash
                    && matches!(state, AuthState::WaitingForQr | AuthState::Connected) =>
                {
                    restarted_auth = true;
                }
                _ => {}
            }
            app.reduce(event);
        }
        if saw_crash && saw_disconnected && restarted_auth {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    check(
        saw_crash,
        "supervisor never emitted SidecarCrashed for WhatsApp",
    )?;
    check(
        saw_disconnected,
        "L5 failed: WhatsApp auth did not move to Disconnected after the crash",
    )?;
    check(
        restarted_auth,
        "respawned sidecar did not emit auth again (Start was not replayed)",
    )?;
    check(
        matches!(
            app.auth_state(Platform::WhatsApp),
            AuthState::WaitingForQr | AuthState::Connected
        ),
        "WhatsApp did not return to a live auth state after restart",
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

    // Stop is terminal, and selecting WhatsApp again asks for a fresh
    // supervisor (`should_attach`).
    provider.stop();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && provider.phase() != SidecarPhase::Stopped {
        std::thread::sleep(Duration::from_millis(20));
    }
    check(
        provider.phase() == SidecarPhase::Stopped,
        "Stop must leave the supervisor Stopped",
    )?;
    check(
        provider.should_reattach(),
        "a Stopped provider asks the UI for a fresh supervisor",
    )?;
    check(
        should_attach(Some(SidecarPhase::Stopped)),
        "ensure_whatsapp must spawn a fresh supervisor after Stop",
    )?;
    check(
        !should_attach(Some(SidecarPhase::Running)),
        "a Running provider must not be duplicated",
    )?;
    check(
        !should_attach(Some(SidecarPhase::Backoff)),
        "a Backoff provider must not be duplicated",
    )?;

    // Pure law mirrors.
    check(
        phase_transition(SidecarPhase::Running, SidecarSignal::Crash) == SidecarPhase::Backoff,
        "crash must enter Backoff",
    )?;
    check(
        phase_transition(SidecarPhase::Backoff, SidecarSignal::Restart) == SidecarPhase::Running,
        "restart must return Running",
    )?;
    check(
        phase_transition(SidecarPhase::Stopped, SidecarSignal::Restart) == SidecarPhase::Stopped,
        "Stopped must be terminal",
    )?;
    check(
        whatsapp_auth_transition(AuthState::Disconnected, WhatsAppAuthSignal::PairOk)
            == AuthState::Connected,
        "pair success must connect",
    )?;
    check(
        whatsapp_auth_transition(AuthState::Disconnected, WhatsAppAuthSignal::RestoredOk)
            == AuthState::Connected,
        "restored session must connect",
    )?;
    check(
        whatsapp_auth_transition(AuthState::Connected, WhatsAppAuthSignal::QrWait)
            == AuthState::WaitingForQr,
        "QR wait must not connect",
    )?;
    check(
        whatsapp_auth_transition(AuthState::Connected, WhatsAppAuthSignal::WaOffline)
            == AuthState::Disconnected,
        "crash must disconnect",
    )?;
    check(
        backoff_after_run(Backoff::B8000, true) == Backoff::B250,
        "a healthy run must reset backoff",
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

    // T-24 fix: a chunk that never reports 100% still settles UpToDate after
    // the quiet window (the watchdog owns the fallback).
    let partial_fixture = root
        .join("sidecar-go")
        .join("testdata")
        .join("history_sync_partial.json");
    let partial_fixture_text = partial_fixture
        .to_str()
        .ok_or("partial history fixture path is not UTF-8")?;
    let partial_phases = collect_sync_phases(
        &binary,
        &temp.join("partial-data"),
        &[
            ("CHATMUX_SYNC_QUIET_MS", "300"),
            ("CHATMUX_TEST_HISTORY_FIXTURE", partial_fixture_text),
        ],
        Some(SyncPhase::UpToDate),
        Duration::from_secs(10),
    )?;
    check(
        partial_phases.contains(&SyncPhase::Syncing),
        "partial history sync never emitted Syncing",
    )?;

    // T-24 fix: a restored session has no new history, so it goes straight to
    // UpToDate and must never report the missing-history Error.
    let restored_phases = collect_sync_phases(
        &binary,
        &temp.join("restored-data"),
        &[
            ("CHATMUX_TEST_FAKE_CONNECTED", "restored_session"),
            ("CHATMUX_SYNC_HISTORY_TIMEOUT_MS", "300"),
        ],
        // Wait on the event itself, not a fixed sleep: under parallel load the
        // Go binary can take longer to start, but 15 s is a real hang.
        Some(SyncPhase::UpToDate),
        Duration::from_secs(15),
    )?;
    check(
        restored_phases.contains(&SyncPhase::UpToDate),
        "restored session did not report UpToDate",
    )?;
    check(
        !restored_phases.contains(&SyncPhase::Error),
        "restored session wrongly reported a missing-history Error",
    )?;

    // T-24 fix: a FRESH pairing that receives no history chunk reports Error
    // instead of pretending it is still syncing forever.
    let error_phases = collect_sync_phases(
        &binary,
        &temp.join("error-data"),
        &[
            ("CHATMUX_TEST_FAKE_CONNECTED", "pair_success"),
            ("CHATMUX_SYNC_HISTORY_TIMEOUT_MS", "300"),
        ],
        Some(SyncPhase::Error),
        Duration::from_secs(10),
    )?;
    check(
        error_phases.contains(&SyncPhase::Connecting),
        "no-history watchdog did not emit Connecting first",
    )?;

    // T-24 fix: terminating mid-Syncing must stop the watchdog before the
    // crash event, so a dead session cannot become UpToDate later.
    terminate_mid_sync_has_no_stale_progress(
        &binary,
        &temp.join("crash-data"),
        &[
            ("CHATMUX_TEST_FAKE_CONNECTED", "pair_success"),
            ("CHATMUX_TEST_HISTORY_FIXTURE", partial_fixture_text),
            ("CHATMUX_SYNC_QUIET_MS", "500"),
            ("CHATMUX_SYNC_HISTORY_TIMEOUT_MS", "10000"),
        ],
        Duration::from_millis(500),
    )?;

    let _ = WhatsAppMark;
    let _ = fs::remove_dir_all(&temp);
    println!("sidecar_smoke: OK");
    Ok(())
}
