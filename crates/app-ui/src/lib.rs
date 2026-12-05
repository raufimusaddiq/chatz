//! Phase 1 Rune UI skeleton: platform sidebar, virtualized room list, chat area.
//!
//! Single-owner state: every `AppState` mutation goes through `AppState::reduce`
//! in [`poll`], outside the render pass. [`view`] only borrows `&Ui`.
//! Background mock provider -> bounded tokio mpsc(256) -> poll -> reduce.
//!
//! Lives in a library so `examples/ui_smoke.rs` can render the real [`view`]
//! headless: `run` is the windowed binary, `headless_spec` the provider-free one.

#![forbid(unsafe_code)]

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chat_core::{
    AppAction, AppState, AuthInput, AuthState, ChatProvider, FetchOutcome, HistoryShift,
    MessageContent, MessageId, MessageStatus, Platform, ProviderEvent, Room, RoomId,
    SEARCH_PAGE_MAX, Settings, Store, UnifiedMessage, WindowState, burst_individual, burst_summary,
    exhausted_after_fetch, fetch_clears_guard, history_fetch_allowed, is_live_message,
    notifications_allowed, notify_decision, notify_on_new_row, own_message_while_shifted,
    toast_body, toast_preview, window_capacity,
};
use provider_sidecar::{
    InstagramMark, InstagramProvider, MessengerMark, MessengerProvider, SidecarConfig,
    WhatsAppMark, WhatsAppProvider,
};
use provider_slack::{SlackAppConfig, SlackCommand, SlackMark, SlackProvider};
use provider_telegram::{TelegramCommand, TelegramConfig, TelegramMark, TelegramProvider};
use qrcodegen::{QrCode, QrCodeEcc};
use rune::tok::{self, Theme, motion, radius, space, type_};
use rune::{
    AppSpec, Cx, El, GrowthSpec, ScrollSpec, SystemMaterial, Taskbar, TextEdit, TextStyle, Tray,
    TrayEvent, TrayIcon, TrayItem, TraySpec, Tx, Waker, WindowHandle, col, el, row, text,
    text_input,
};
use tokio::sync::mpsc;
use zeroize::Zeroize;

/// Bounded provider -> UI channel (BLUEPRINT 7D: no unbounded channels).
const CHANNEL_CAPACITY: usize = 256;

/// Messages per older-history page (BLUEPRINT 7D).
const HISTORY_PAGE: u32 = 50;

/// Backstop for a provider fetch that never reports done.
const HISTORY_FETCH_TIMEOUT: Duration = Duration::from_secs(15);

/// The per-OS Go sidecar, built by `build.rs` and embedded so end users install
/// one thing (T-16, BLUEPRINT 8C.4). `provider-sidecar` extracts and
/// sha256-verifies it before every spawn.
static SIDECAR_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/wa-sidecar-image"));

/// Mock provider -> UI events, applied by `poll` on the UI thread.
static WAKER: OnceLock<Waker> = OnceLock::new();

#[derive(Debug)]
enum UiCommand {
    SendText {
        platform: Platform,
        room_id: RoomId,
        text: String,
    },
    /// Ask the provider to publish a read receipt. The mock simply acks it.
    MarkRead { platform: Platform, room_id: RoomId },
}

/// The screen drawn this frame. The Welcome screen opens when no account is
/// connected; Settings is reachable from the sidebar and the welcome card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Main,
    Welcome,
    Settings,
}

pub struct Ui {
    app: AppState,
    screen: Screen,
    /// User settings loaded from `settings.json` in the app data dir.
    settings: Settings,
    data_dir: PathBuf,
    sidecar_dir: PathBuf,
    settings_path: PathBuf,
    /// Platform whose "Remove data" button is waiting for a second press.
    purge_confirm: Option<Platform>,
    composer: TextEdit,
    /// Code / cookie paste for the Meta panels.
    auth_input: TextEdit,
    /// Username or email for the Meta password login.
    auth_user: TextEdit,
    /// The Meta panel is showing the guided cookie import instead of the
    /// username/password form.
    auth_cookie_mode: bool,
    /// Latest Meta challenge/failure detail (`challenge:totp`,
    /// `rate_limited:60`, `unsupported`, ...), shown in the panel.
    auth_detail: Option<String>,
    /// Per-platform wall-clock cooldown after a 429. No submit before it ends.
    meta_cooldown: BTreeMap<Platform, i64>,
    events: mpsc::Receiver<ProviderEvent>,
    events_tx: mpsc::Sender<ProviderEvent>,
    commands: mpsc::Sender<UiCommand>,
    telegram: Option<TelegramProvider>,
    whatsapp: Option<WhatsAppProvider>,
    instagram: Option<InstagramProvider>,
    messenger: Option<MessengerProvider>,
    slack: Option<SlackProvider>,
    /// Latest QR payload from the WhatsApp sidecar (AuthChanged detail).
    wa_qr: Option<String>,
    store: Option<Store>,
    /// Last persistence failure, rendered as a visible notice.
    store_error: Option<String>,
    /// Last auth failure text from the provider, shown in the auth panel.
    auth_error: Option<String>,
    /// Non-error auth progress (e.g. "Opening your browser…").
    slack_auth_detail: Option<String>,
    active: Platform,
    selected: Option<(Platform, RoomId)>,
    /// Global search box and the page it last loaded.
    search: TextEdit,
    search_query: String,
    search_hits: Vec<UnifiedMessage>,
    search_offset: u32,
    search_done: bool,
    search_error: Option<String>,
    /// Muted rooms are silent; the tray can flip this while the window is away.
    muted: bool,
    /// Per-platform live watermark: app start or the latest connect. Messages
    /// at/after it are live; old sync/replay is backfill and never toasts.
    live_since: BTreeMap<Platform, i64>,
    /// Native window handle, used for the taskbar unread badge.
    window: Option<WindowHandle>,
    /// Owns the tray icon/thread for the app's lifetime.
    tray: Option<Tray>,
    /// Last total pushed to the tray tooltip and taskbar badge.
    last_unread: u32,
    /// Message a search result jumped to, highlighted in the chat.
    highlight: Option<MessageId>,
    /// Room whose top visible row asked for an older page; loaded by `poll`
    /// off the render path so SQLite never blocks a frame.
    history_wanted: Option<(Platform, RoomId)>,
    /// Room whose bottom visible row asked for the next newer page.
    history_next_wanted: Option<(Platform, RoomId)>,
    /// Older-history provider fetch outstanding (one per room).
    history_older_in_flight: BTreeSet<(Platform, RoomId)>,
    /// Newer-history SQLite page outstanding (separate guard, never blocks up).
    history_newer_in_flight: BTreeSet<(Platform, RoomId)>,
    /// Backstop deadline for an older provider fetch that never answers.
    history_fetch_deadline: BTreeMap<(Platform, RoomId), Instant>,
    /// Rooms whose SQLite history is exhausted; provider fallback may run.
    history_exhausted: BTreeSet<(Platform, RoomId)>,
    /// Oldest id already requested from the provider, so an unchanged top does
    /// not request the same page again.
    history_fetch_cursor: BTreeMap<(Platform, RoomId), MessageId>,
}

impl std::fmt::Debug for Ui {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ui")
            .field("active", &self.active)
            .field("selected", &self.selected)
            .field("muted", &self.muted)
            .field("unread", &self.app.total_unread())
            .finish_non_exhaustive()
    }
}

/// The windowed app: real providers plus the mock seed.
pub fn app_spec() -> AppSpec<Ui> {
    AppSpec::<Ui> {
        setup: Some(setup),
        poll: Some(poll),
        ..AppSpec::new("ChatMux", (1280.0, 800.0), init, view)
    }
}

/// Runs the real app on this machine's window server.
///
/// Closing the window keeps the process alive and hides to the tray; Quit from
/// the tray (or the menu) ends the loop, which drops the supervisors so the
/// sidecar's job object kills it (BLUEPRINT 8C).
pub fn run() {
    let app = rune::App::new(app_spec())
        .keep_running()
        .on_close(|s: &mut Ui, _tx| {
            if let Some(window) = s.window.as_ref() {
                window.hide();
            }
        });
    let app_handle = app.handle();
    let ready = app_handle.clone();
    let app = app.on_ready(move |window: &WindowHandle| {
        let owned = window.clone();
        ready.update(move |s, _| {
            s.window = Some(owned.clone());
            // Settings: "start minimized to tray" hides before the first paint.
            if s.settings.start_minimized {
                owned.hide();
            }
        });
        let tray_handle = app_handle.clone();
        ready.update(move |s, _| {
            if s.tray.is_none() {
                // ponytail: macOS has no tray in this rune revision; the app
                // still runs, with close-to-tray behaving as hide.
                match make_tray(tray_handle.clone()) {
                    Ok(tray) => {
                        let total = s.app.total_unread();
                        s.last_unread = total;
                        tray.set_tooltip(unread_tooltip(total));
                        publish_badge(s.window.as_ref(), total);
                        s.tray = Some(tray);
                    }
                    Err(error) => eprintln!("chatmux: tray unavailable: {error}"),
                }
            }
        });
    });
    app.run();
}

/// Builds the system tray: primary click and "Show" reopen, "Quit" exits.
fn make_tray(handle: rune::AppHandle<Ui>) -> Result<Tray, rune::TrayError> {
    let spec = TraySpec::new("chatmux", "ChatMux", tray_icon())
        .tooltip("ChatMux")
        .menu(vec![
            TrayItem::action("show", "Show ChatMux"),
            TrayItem::action("quit", "Quit ChatMux"),
        ]);
    Tray::new(spec, move |event| match event {
        TrayEvent::Activate { .. } => {
            handle.show();
            handle.focus();
        }
        TrayEvent::Menu(id) => match id.as_str() {
            "show" => {
                handle.show();
                handle.focus();
            }
            "quit" => handle.quit(),
            _ => {}
        },
        _ => {}
    })
}

/// A small opaque disc, built in-process so no asset pipeline is needed.
fn tray_icon() -> TrayIcon {
    const SIZE: u32 = 16;
    let mut pixels = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    let center = (SIZE as i32 - 1) / 2;
    for y in 0..SIZE as i32 {
        for x in 0..SIZE as i32 {
            let dx = x - center;
            let dy = y - center;
            let inside = dx * dx + dy * dy <= 49;
            let (r, g, b, a) = if inside {
                (82_u8, 156_u8, 255_u8, 255_u8)
            } else {
                (0, 0, 0, 0)
            };
            pixels.extend_from_slice(&[r, g, b, a]);
        }
    }
    TrayIcon::rgba(SIZE, SIZE, pixels)
}

/// The same layout with no window: seeded state only, no providers, no store.
/// Renders the main view in `examples/ui_smoke.rs`.
pub fn headless_spec() -> AppSpec<Ui> {
    AppSpec::new("ChatMux", (1280.0, 800.0), headless_init, view)
}

/// The main, Welcome or Settings screen for the headless smoke and snapshots.
pub fn headless_spec_for(screen: Screen) -> AppSpec<Ui> {
    match screen {
        Screen::Main => headless_spec(),
        Screen::Welcome => AppSpec::new("ChatMux", (1280.0, 800.0), headless_welcome_init, view),
        Screen::Settings => AppSpec::new("ChatMux", (1280.0, 800.0), headless_settings_init, view),
    }
}

fn headless_welcome_init() -> Ui {
    let mut ui = headless_init();
    ui.screen = Screen::Welcome;
    ui
}

fn headless_settings_init() -> Ui {
    let mut ui = headless_init();
    ui.screen = Screen::Settings;
    ui
}

/// The Welcome screen starts only on a fresh install with nothing connected.
/// Mirrors `welcome_start` in `spec/LAWS.bend`.
///
/// LAW: welcome_start_fresh
/// LAW: welcome_start_done
/// LAW: welcome_start_connected
fn welcome_start(welcome_done: bool, connected: bool) -> bool {
    !welcome_done && !connected
}

fn headless_init() -> Ui {
    let (events_tx, events) = mpsc::channel::<ProviderEvent>(CHANNEL_CAPACITY);
    let (commands, _command_rx) = mpsc::channel::<UiCommand>(CHANNEL_CAPACITY);
    let app = seed_state();
    let selected = first_room(&app, Platform::Telegram);
    Ui {
        app,
        screen: Screen::Main,
        settings: Settings::default(),
        data_dir: PathBuf::from(".chatmux"),
        sidecar_dir: PathBuf::from(".chatmux-sidecar"),
        settings_path: PathBuf::from(".chatmux").join("settings.json"),
        purge_confirm: None,
        composer: TextEdit::new(""),
        auth_input: TextEdit::new(""),
        auth_user: TextEdit::new(""),
        auth_cookie_mode: false,
        auth_detail: None,
        meta_cooldown: BTreeMap::new(),
        events,
        events_tx,
        commands,
        telegram: None,
        whatsapp: None,
        instagram: None,
        messenger: None,
        slack: None,
        wa_qr: None,
        store: None,
        store_error: None,
        auth_error: None,
        slack_auth_detail: None,
        active: Platform::Telegram,
        selected,
        search: TextEdit::new(""),
        search_query: String::new(),
        search_hits: Vec::new(),
        search_offset: 0,
        search_done: true,
        search_error: None,
        muted: false,
        live_since: BTreeMap::new(),
        window: None,
        tray: None,
        last_unread: 0,
        highlight: None,
        history_wanted: None,
        history_next_wanted: None,
        history_older_in_flight: BTreeSet::new(),
        history_newer_in_flight: BTreeSet::new(),
        history_fetch_deadline: BTreeMap::new(),
        history_exhausted: BTreeSet::new(),
        history_fetch_cursor: BTreeMap::new(),
    }
}

fn setup(_s: &mut Ui, waker: Waker) {
    let _ = WAKER.set(waker);
}

/// Drains provider events and applies them through the single reducer. Runs
/// between frames, never inside `view`.
fn poll(s: &mut Ui, _now: f64, _tx: &mut Tx) -> bool {
    let mut changed = false;
    let mut eligible: Vec<UnifiedMessage> = Vec::new();
    // Backstop: a provider that never answers settles as a timeout.
    let deadline = Instant::now();
    let expired: Vec<(Platform, RoomId)> = s
        .history_fetch_deadline
        .iter()
        .filter(|(_, due)| **due <= deadline)
        .map(|(key, _)| key.clone())
        .collect();
    for key in expired {
        changed = resolve_older_fetch(s, &key, FetchOutcome::Timeout, 0) || changed;
    }
    while let Ok(event) = s.events.try_recv() {
        // Real-time provider events are persisted before the reducer sees them,
        // so SQLite and RAM apply the same idempotent upsert. SQLite reports
        // whether the row was new; only that answer may bump unread or toast.
        // A failure must be visible: never discard it and never log bodies.
        let mut inserted: Option<bool> = None;
        if let ProviderEvent::MessageReceived { message } = &event
            && let Some(store) = s.store.as_ref()
        {
            match store.upsert_message(message) {
                Ok(is_new_row) => inserted = Some(is_new_row),
                Err(error) => {
                    let text = format!("store upsert failed: {error}");
                    eprintln!("chatmux: {text}");
                    s.store_error = Some(text);
                    inserted = Some(false);
                }
            }
        }
        // Provider history arrives as MessageReceived at/behind the live
        // watermark. It goes to SQLite only and is paged in from there, so it
        // can never count for unread or the new-message pill.
        let mut history_row = false;
        if let ProviderEvent::MessageReceived { message } = &event {
            let watermark = s.live_since.get(&message.platform()).copied().unwrap_or(0);
            history_row = message.timestamp() < watermark;
        }
        let own_jump = if let ProviderEvent::MessageReceived { message } = &event {
            let active = s.selected.as_ref().is_some_and(|selected| {
                selected.0 == message.platform()
                    && selected.1.as_str() == message.room_id().as_str()
            });
            active
                && s.app
                    .room(message.platform(), message.room_id())
                    .is_some_and(|state| {
                        own_message_while_shifted(state.window_state(), message.is_from_me())
                    })
        } else {
            false
        };
        // Gather what a toast would need before the reducer consumes the event.
        let mut incoming: Option<(bool, bool, UnifiedMessage)> = None;
        if let ProviderEvent::MessageReceived { message } = &event
            && !history_row
        {
            let active = s.selected.as_ref().is_some_and(|(platform, room_id)| {
                *platform == message.platform() && room_id.as_str() == message.room_id().as_str()
            });
            let watermark = s.live_since.get(&message.platform()).copied().unwrap_or(0);
            let live = is_live_message(message.timestamp(), watermark, false);
            incoming = Some((active, live, message.clone()));
        }
        // A status event for a row outside the RAM window still advances it in
        // SQLite through the same L1 transition.
        if let ProviderEvent::MessageStatusUpdated {
            platform,
            room_id,
            message_id,
            status,
        } = &event
            && let Some(store) = s.store.as_ref()
            && let Err(error) = store.advance_status(*platform, room_id, message_id, *status)
        {
            let text = format!("store status update failed: {error}");
            eprintln!("chatmux: {text}");
            s.store_error = Some(text);
        }
        // A settled provider fetch always releases the older guard.
        if let ProviderEvent::HistoryFetchDone {
            platform,
            room_id,
            rows,
        } = &event
        {
            let key = (*platform, room_id.clone());
            resolve_older_fetch(s, &key, FetchOutcome::Done, *rows);
            if *rows > 0
                && s.selected.as_ref().is_some_and(|selected| {
                    selected.0 == *platform && selected.1.as_str() == room_id.as_str()
                })
            {
                // The rows are in SQLite now: page them in from there.
                s.history_wanted = Some(key);
            }
        }
        // A connect (re)sets the live watermark: pre-connect sync is backfill.
        if let ProviderEvent::AuthChanged {
            platform,
            state: AuthState::Connected,
            ..
        } = &event
        {
            s.live_since.insert(*platform, now_ms());
        }
        if let ProviderEvent::AuthChanged { state, detail, .. } = &event {
            match state {
                AuthState::Error => {
                    s.auth_error = detail.clone();
                    s.slack_auth_detail = None;
                }
                AuthState::Connected => {
                    s.auth_error = None;
                    s.slack_auth_detail = None;
                    // A saved session may connect right after launch.
                    if s.screen == Screen::Welcome {
                        s.screen = Screen::Main;
                    }
                    if !s.settings.welcome_done {
                        s.settings.welcome_done = true;
                        save_settings(s);
                    }
                }
                _ => {
                    s.auth_error = None;
                    s.slack_auth_detail = detail.clone();
                }
            }
        }
        if let ProviderEvent::AuthChanged {
            platform,
            state,
            detail,
            ..
        } = &event
            && matches!(platform, Platform::Instagram | Platform::Messenger)
        {
            s.auth_detail = detail.clone();
            // The password and code never stay in UI state after an outcome.
            s.auth_input.text.clear();
            s.auth_input.set_caret(0);
            s.auth_user.text.clear();
            s.auth_user.set_caret(0);
            if *state == AuthState::Connected {
                s.auth_cookie_mode = false;
            }
            if let Some(seconds) = detail
                .as_deref()
                .and_then(|value| value.strip_prefix("rate_limited:"))
                && let Ok(seconds) = seconds.parse::<u64>()
            {
                let until = now_ms().saturating_add(
                    i64::try_from(seconds)
                        .unwrap_or(i64::MAX / 1000)
                        .saturating_mul(1000),
                );
                s.meta_cooldown.insert(*platform, until);
            }
        }
        // The QR payload rides on AuthChanged.detail while waiting for a scan;
        // any other WhatsApp auth state invalidates the on-screen code.
        if let ProviderEvent::AuthChanged {
            platform: Platform::WhatsApp,
            state,
            detail,
            ..
        } = &event
        {
            s.wa_qr = if *state == AuthState::WaitingForQr {
                detail.clone()
            } else {
                None
            };
        }
        // `reduce` reports whether this message was a first delivery. A
        // redelivery/upsert therefore cannot toast again (notify_once_per_message).
        let is_new = if history_row {
            // Persisted above; history enters the window only via SQLite paging.
            false
        } else if let ProviderEvent::MessageReceived { message } = &event
            && let Some(is_new_row) = inserted
        {
            s.app.reduce(AppAction::MessageArrived {
                message: message.clone(),
                is_new_row,
            })
        } else {
            s.app.reduce(event)
        };
        if own_jump {
            // Own send while scrolled up: reload the newest page so it shows.
            jump_to_latest(s);
        }
        if let Some((active, live, message)) = incoming
            && notify_on_new_row(
                notifications_allowed(
                    s.settings.notifications,
                    notify_decision(message.is_from_me(), active, s.muted, live, is_new),
                ),
                is_new,
            )
        {
            eligible.push(message);
        }
        changed = true;
    }
    // SQLite paging runs here, between frames, never inside `view`.
    if let Some((platform, room_id)) = s.history_wanted.take() {
        load_older(s, platform, room_id);
        changed = true;
    }
    if let Some((platform, room_id)) = s.history_next_wanted.take() {
        load_newer(s, platform, room_id);
        changed = true;
    }
    show_notifications(&s.app, s.settings, &eligible);
    publish_unread(s);
    changed
}

/// Shows at most `INDIVIDUAL_TOASTS` individual toasts and collapses the rest
/// into one summary, so a poll produces `TOAST_BUDGET` toasts at most.
fn show_notifications(app: &AppState, settings: Settings, messages: &[UnifiedMessage]) {
    let mut shown = 0_usize;
    for (index, message) in messages.iter().enumerate() {
        if burst_individual(index) {
            notify_incoming(app, settings, message);
            shown = shown.saturating_add(1);
        }
    }
    if burst_summary(messages.len()) {
        notify_summary(messages.len().saturating_sub(shown));
    }
}

/// Pushes the summed unread count to the tray tooltip and the taskbar badge.
/// Runs on the UI thread, only when the number changed.
fn publish_unread(s: &mut Ui) {
    let total = s.app.total_unread();
    if total == s.last_unread {
        return;
    }
    s.last_unread = total;
    if let Some(tray) = s.tray.as_ref() {
        tray.set_tooltip(unread_tooltip(total));
    }
    publish_badge(s.window.as_ref(), total);
}

fn unread_tooltip(total: u32) -> String {
    if total == 0 {
        String::from("ChatMux")
    } else {
        format!("ChatMux - {total} unread")
    }
}

fn publish_badge(window: Option<&WindowHandle>, total: u32) {
    if let Some(window) = window {
        window.set_taskbar(Taskbar::new().badge(total, format!("{total} unread messages")));
    }
}

/// Shows one native toast for a message the gate already allowed. Failures are
/// visible on the console but never log message bodies.
fn notify_incoming(app: &AppState, settings: Settings, message: &UnifiedMessage) {
    let sender = app
        .rooms()
        .find(|room| {
            room.platform == message.platform() && room.id.as_str() == message.room_id().as_str()
        })
        .map_or_else(|| message.room_id().to_string(), |room| room.name.clone());
    let body = match message.content() {
        MessageContent::Text(text) => text.clone(),
        MessageContent::Image { .. } => String::from("[image]"),
        MessageContent::File { name } => format!("[file {name}]"),
        MessageContent::Unsupported => String::from("New message"),
    };
    // Only the sender and a stripped, capped preview ever reach the toast.
    let sender = toast_preview(&sender);
    let body = toast_preview(&body);
    // Settings: previews off keeps the sender and sends an empty body.
    let body = toast_body(settings.previews, &body);
    if let Err(error) = notify_rust::Notification::new()
        .appname("ChatMux")
        .summary(&sender)
        .body(body)
        .show()
    {
        eprintln!("chatmux: notification failed: {error}");
    }
}

/// One toast for everything a burst collapsed.
fn notify_summary(count: usize) {
    if count == 0 {
        return;
    }
    let body = format!("{count} new messages");
    if let Err(error) = notify_rust::Notification::new()
        .appname("ChatMux")
        .summary("ChatMux")
        .body(&body)
        .show()
    {
        eprintln!("chatmux: notification failed: {error}");
    }
}

fn init() -> Ui {
    let (event_tx, event_rx) = mpsc::channel::<ProviderEvent>(CHANNEL_CAPACITY);
    let (command_tx, command_rx) = mpsc::channel::<UiCommand>(CHANNEL_CAPACITY);
    spawn_mock(command_rx, event_tx.clone());
    let (telegram, auth_error) = spawn_telegram(event_tx.clone());
    let slack = spawn_slack(event_tx.clone());
    let app = seed_state();
    let data_dir = app_data_dir();
    let sidecar_dir = sidecar_data_dir();
    let settings_path = data_dir.join("settings.json");
    let settings = Settings::load(&settings_path);
    let (store, store_error) = match open_store(&data_dir) {
        Ok(store) => (Some(store), None),
        Err(error) => {
            eprintln!("chatmux: {error}");
            (None, Some(error))
        }
    };

    let mut ui = Ui {
        app,
        screen: if welcome_start(settings.welcome_done, false) {
            Screen::Welcome
        } else {
            Screen::Main
        },
        settings,
        data_dir,
        sidecar_dir,
        settings_path,
        purge_confirm: None,
        composer: TextEdit::new(""),
        auth_input: TextEdit::new(""),
        auth_user: TextEdit::new(""),
        auth_cookie_mode: false,
        auth_detail: None,
        meta_cooldown: BTreeMap::new(),
        events: event_rx,
        events_tx: event_tx,
        commands: command_tx,
        telegram,
        whatsapp: None,
        instagram: None,
        messenger: None,
        slack,
        wa_qr: None,
        store,
        store_error,
        auth_error,
        slack_auth_detail: None,
        active: Platform::Telegram,
        selected: None,
        search: TextEdit::new(""),
        search_query: String::new(),
        search_hits: Vec::new(),
        search_offset: 0,
        search_done: true,
        search_error: None,
        muted: false,
        live_since: BTreeMap::new(),
        window: None,
        tray: None,
        last_unread: 0,
        highlight: None,
        history_wanted: None,
        history_next_wanted: None,
        history_older_in_flight: BTreeSet::new(),
        history_newer_in_flight: BTreeSet::new(),
        history_fetch_deadline: BTreeMap::new(),
        history_exhausted: BTreeSet::new(),
        history_fetch_cursor: BTreeMap::new(),
    };
    // Everything already on disk or in a provider backlog predates this launch.
    let started = now_ms();
    for platform in [
        Platform::Telegram,
        Platform::WhatsApp,
        Platform::Instagram,
        Platform::Messenger,
        Platform::Slack,
    ] {
        ui.live_since.insert(platform, started);
    }
    // The initially shown room counts as opened: clear its badge through reduce.
    if let Some((platform, room_id)) = first_room(&ui.app, Platform::Telegram) {
        open_room(&mut ui, platform, room_id);
    }
    ui
}

/// Runs the search box query from the first page.
fn run_search(s: &mut Ui) {
    let query = s.search.text.trim().to_owned();
    s.search_offset = 0;
    s.search_hits.clear();
    s.search_error = None;
    s.search_query = query;
    s.search_done = s.search_query.is_empty();
    if !s.search_done {
        load_search_page(s);
    }
}

/// Appends the next FTS5 page through the bounded store API.
fn load_search_page(s: &mut Ui) {
    let Some(store) = s.store.as_ref() else {
        s.search_error = Some(String::from("Search needs the local store."));
        s.search_done = true;
        return;
    };
    let query = s.search_query.clone();
    let offset = s.search_offset;
    match store.search_page(&query, offset, SEARCH_PAGE_MAX) {
        Ok(page) => {
            s.search_offset = page.next_offset();
            s.search_done = !page.has_more();
            s.search_hits.extend(page.hits().iter().cloned());
        }
        Err(error) => {
            s.search_error = Some(format!("search failed: {error}"));
            s.search_done = true;
        }
    }
}

/// Loads one older page for a room. SQLite first; when SQLite has no more,
/// ask the provider for history at most once per room and per cursor.
fn load_older(s: &mut Ui, platform: Platform, room_id: RoomId) {
    let key = (platform, room_id.clone());
    let cursor = s
        .app
        .room(platform, &room_id)
        .and_then(|state| state.messages().next())
        .map(|message| (message.timestamp(), message.id().clone()));
    let newest = s
        .app
        .room(platform, &room_id)
        .and_then(|state| state.messages().last())
        .map(|message| (message.timestamp(), message.id().clone()));
    let current_len = s
        .app
        .room(platform, &room_id)
        .map_or(0, |state| state.messages().count());
    let before = cursor.as_ref().map(|(timestamp, id)| (*timestamp, id));
    let page = match s.store.as_ref() {
        Some(_) if !s.history_exhausted.contains(&key) => {
            match s
                .store
                .as_ref()
                .map(|store| store.page_before(platform, &room_id, before, HISTORY_PAGE))
            {
                Some(Ok(messages)) => Some(messages),
                Some(Err(error)) => {
                    s.store_error = Some(format!("history page failed: {error}"));
                    None
                }
                None => None,
            }
        }
        _ => None,
    };
    if let Some(messages) = page
        && !messages.is_empty()
    {
        // The newest row survives an older page only while the merged window
        // fits under the cap; an overflowing shift moves AtLatest to Shifted.
        let at_latest = current_len.saturating_add(messages.len()) <= window_capacity()
            && newest.as_ref().is_some_and(|(timestamp, id)| {
                s.store.as_ref().is_some_and(|store| {
                    store
                        .has_newer(platform, &room_id, (*timestamp, id))
                        .is_ok_and(|newer| !newer)
                })
            });
        s.history_older_in_flight.remove(&key);
        s.app.reduce(AppAction::HistoryLoaded {
            platform,
            room_id,
            messages,
            shift: HistoryShift::Older,
            at_latest,
        });
        return;
    }
    // Reached the top of SQLite: fall back to the provider, one fetch at a
    // time. An unchanged top must not request the same page twice.
    s.history_exhausted.insert(key.clone());
    let oldest = cursor.map(|(_, id)| id);
    if s.history_fetch_cursor.get(&key) == oldest.as_ref()
        || !history_fetch_allowed(s.history_older_in_flight.contains(&key))
    {
        return;
    }
    if request_provider_history(s, platform, &room_id, oldest.clone()) {
        s.history_older_in_flight.insert(key.clone());
        s.history_fetch_deadline
            .insert(key.clone(), Instant::now() + HISTORY_FETCH_TIMEOUT);
        if let Some(id) = oldest {
            s.history_fetch_cursor.insert(key, id);
        }
        // WhatsApp's sidecar fetch is a no-op: resolve it immediately with 0.
        if platform == Platform::WhatsApp {
            let _ = s.events_tx.try_send(ProviderEvent::HistoryFetchDone {
                platform,
                room_id,
                rows: 0,
            });
        }
    }
}

/// The older guard always returns to idle on done/fail/timeout. A fetch that
/// persisted rows clears SQLite exhaustion and the old cursor.
fn resolve_older_fetch(
    s: &mut Ui,
    key: &(Platform, RoomId),
    outcome: FetchOutcome,
    rows: u32,
) -> bool {
    if !fetch_clears_guard(outcome) {
        return false;
    }
    s.history_older_in_flight.remove(key);
    s.history_fetch_deadline.remove(key);
    if exhausted_after_fetch(true, rows) {
        s.history_exhausted.insert(key.clone());
    } else {
        s.history_exhausted.remove(key);
        s.history_fetch_cursor.remove(key);
    }
    true
}

/// Newer paging has its own guard so an older provider fetch cannot block it.
fn load_newer(s: &mut Ui, platform: Platform, room_id: RoomId) {
    let key = (platform, room_id.clone());
    s.history_newer_in_flight.insert(key.clone());
    load_newer_page(s, platform, room_id);
    s.history_newer_in_flight.remove(&key);
}

/// Loads the next newer SQLite page while shifted, trimming the oldest end.
/// When no newer row remains, the reducer returns the window to AtLatest.
fn load_newer_page(s: &mut Ui, platform: Platform, room_id: RoomId) {
    let Some(newest) = s
        .app
        .room(platform, &room_id)
        .and_then(|state| state.messages().last())
        .map(|message| (message.timestamp(), message.id().clone()))
    else {
        jump_to_latest(s);
        return;
    };
    let page = match s.store.as_ref() {
        Some(store) => store.page_after(platform, &room_id, (newest.0, &newest.1), HISTORY_PAGE),
        None => return,
    };
    match page {
        Ok(messages) => {
            let candidate = messages.last().map_or(newest, |message| {
                (message.timestamp(), message.id().clone())
            });
            let at_latest = s.store.as_ref().is_some_and(|store| {
                store
                    .has_newer(platform, &room_id, (candidate.0, &candidate.1))
                    .is_ok_and(|newer| !newer)
            });
            s.app.reduce(AppAction::HistoryLoaded {
                platform,
                room_id,
                messages,
                shift: HistoryShift::Newer,
                at_latest,
            });
        }
        Err(error) => s.store_error = Some(format!("history page failed: {error}")),
    }
}

/// Reloads the newest SQLite page and returns the window to AtLatest. The "N
/// new" pill and search jumps both use this path.
fn jump_to_latest(s: &mut Ui) {
    let Some((platform, room_id)) = s.selected.clone() else {
        return;
    };
    let page = s
        .store
        .as_ref()
        .map(|store| store.page_before(platform, &room_id, None, HISTORY_PAGE));
    match page {
        Some(Ok(messages)) => {
            s.history_next_wanted = None;
            s.app.reduce(AppAction::HistoryLoaded {
                platform,
                room_id,
                messages,
                shift: HistoryShift::JumpToLatest,
                at_latest: true,
            });
        }
        Some(Err(error)) => s.store_error = Some(format!("history jump failed: {error}")),
        None => {}
    }
}

/// Sends one `fetch_history` over the provider's own bounded channel.
fn request_provider_history(
    s: &Ui,
    platform: Platform,
    room_id: &RoomId,
    before: Option<MessageId>,
) -> bool {
    match platform {
        Platform::Telegram => s.telegram.as_ref().is_some_and(|provider| {
            provider
                .fetch_history(room_id.clone(), before, HISTORY_PAGE)
                .is_ok()
        }),
        Platform::Slack => s.slack.as_ref().is_some_and(|provider| {
            provider
                .fetch_history(room_id.clone(), before, HISTORY_PAGE)
                .is_ok()
        }),
        Platform::WhatsApp => s.whatsapp.as_ref().is_some_and(|provider| {
            provider
                .fetch_history(room_id.clone(), before, HISTORY_PAGE)
                .is_ok()
        }),
        Platform::Instagram => s.instagram.as_ref().is_some_and(|provider| {
            provider
                .fetch_history(room_id.clone(), before, HISTORY_PAGE)
                .is_ok()
        }),
        Platform::Messenger => s.messenger.as_ref().is_some_and(|provider| {
            provider
                .fetch_history(room_id.clone(), before, HISTORY_PAGE)
                .is_ok()
        }),
    }
}

/// Makes a search hit present in the RAM window. Hits come from SQLite, so an
/// old hit loads the page ending at it before the caller scrolls into view.
fn ensure_message_loaded(
    s: &mut Ui,
    platform: Platform,
    room_id: &RoomId,
    message: &UnifiedMessage,
) {
    let present = s
        .app
        .room(platform, room_id)
        .is_some_and(|state| state.messages().any(|stored| stored.id() == message.id()));
    if present {
        return;
    }
    let at = (message.timestamp(), message.id());
    let page = s
        .store
        .as_ref()
        .map(|store| store.page_at(platform, room_id, at, HISTORY_PAGE));
    match page {
        Some(Ok(messages)) if !messages.is_empty() => {
            let at_latest = messages.last().is_some_and(|newest| {
                s.store.as_ref().is_some_and(|store| {
                    store
                        .has_newer(platform, room_id, (newest.timestamp(), newest.id()))
                        .is_ok_and(|newer| !newer)
                })
            });
            s.app.reduce(AppAction::HistoryLoaded {
                platform,
                room_id: room_id.clone(),
                messages,
                shift: HistoryShift::JumpToLatest,
                at_latest,
            });
        }
        Some(Err(error)) => s.store_error = Some(format!("history jump failed: {error}")),
        _ => {}
    }
}

/// Opens a room. Every mutation goes through the reducer; the provider is only
/// notified over the bounded command channel.
fn open_room(s: &mut Ui, platform: Platform, room_id: RoomId) {
    if platform == Platform::WhatsApp {
        ensure_whatsapp(s);
    }
    if platform == Platform::Instagram {
        ensure_instagram(s);
    }
    if platform == Platform::Messenger {
        ensure_messenger(s);
    }
    s.active = platform;
    s.selected = Some((platform, room_id.clone()));
    s.app.reduce(AppAction::RoomOpened {
        platform,
        room_id: room_id.clone(),
    });
    if platform == Platform::Telegram {
        if let Some(telegram) = s.telegram.as_ref() {
            // Read receipt plus the first page of older history: the events it
            // emits flow back through poll and land in SQLite.
            let _ = telegram.mark_read(room_id.clone());
            let _ = telegram.fetch_history(room_id, None, 50);
        }
        return;
    }
    if platform == Platform::Slack
        && let Some(slack) = s.slack.as_ref()
    {
        // Same path as Telegram: history events flow back through poll and the
        // store upsert, so Slack pages land in SQLite like every provider.
        let _ = slack.mark_read(room_id.clone());
        let _ = slack.fetch_history(room_id, None, 50);
        return;
    }
    // Best effort: a full channel only delays the provider's read receipt.
    // ponytail: 256 deep is plenty ahead; add a retry queue only if it drops.
    let _ = s
        .commands
        .try_send(UiCommand::MarkRead { platform, room_id });
}

fn spawn_mock(mut commands: mpsc::Receiver<UiCommand>, events: mpsc::Sender<ProviderEvent>) {
    let _handle = std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
        {
            Ok(runtime) => runtime,
            Err(_) => return,
        };
        runtime.block_on(async move {
            // Cold start: the provider owns the seed and streams it as owned events.
            for event in seed_events() {
                if !emit(&events, event).await {
                    return;
                }
            }
            let mut sequence: u64 = 0;
            while let Some(command) = commands.recv().await {
                match command {
                    // Mock ack: the UI already cleared unread through reduce,
                    // and there is no server-side read state to update here.
                    UiCommand::MarkRead { platform, room_id } => {
                        let _ = (platform, room_id);
                    }
                    UiCommand::SendText {
                        platform,
                        room_id,
                        text,
                    } => {
                        sequence = sequence.saturating_add(1);
                        let id = MessageId::new(format!("local-{}-{sequence}", platform.as_str()));
                        let message = UnifiedMessage::new(
                            platform,
                            room_id.clone(),
                            id.clone(),
                            now_ms().saturating_add(sequence as i64),
                            true,
                            MessageContent::Text(text),
                        );
                        if !emit(&events, ProviderEvent::MessageReceived { message }).await {
                            return;
                        }
                        let statuses = events.clone();
                        tokio::spawn(async move {
                            for (delay, status) in [
                                (140u64, MessageStatus::Sent),
                                (300, MessageStatus::Delivered),
                                (600, MessageStatus::Read),
                            ] {
                                tokio::time::sleep(Duration::from_millis(delay)).await;
                                let event = ProviderEvent::MessageStatusUpdated {
                                    platform,
                                    room_id: room_id.clone(),
                                    message_id: id.clone(),
                                    status,
                                };
                                if !emit(&statuses, event).await {
                                    return;
                                }
                            }
                        });
                    }
                }
            }
        });
    });
}

/// Sends one owned event over the bounded channel, then wakes the UI thread.
async fn emit(events: &mpsc::Sender<ProviderEvent>, event: ProviderEvent) -> bool {
    if events.send(event).await.is_err() {
        return false;
    }
    if let Some(waker) = WAKER.get() {
        waker();
    }
    true
}

/// Starts the Telegram worker. On a config or runtime error the failure is
/// reported as an `AuthChanged(Error)` event (with detail) so the UI can show
/// it instead of silently sitting on Disconnected.
fn spawn_telegram(
    events: mpsc::Sender<ProviderEvent>,
) -> (Option<TelegramProvider>, Option<String>) {
    let config = match TelegramConfig::load() {
        Ok(config) => config,
        Err(error) => {
            // A baked build serves end users: keep credential names out of the
            // panel and leave the detailed error to the developer's console.
            let text = if provider_telegram::has_baked_credentials() {
                String::from("Telegram is not ready on this device. Try again later.")
            } else {
                format!("telegram setup failed: {error}")
            };
            let _ = events.try_send(ProviderEvent::AuthChanged {
                platform: Platform::Telegram,
                state: AuthState::Error,
                detail: Some(text.clone()),
                flow_id: None,
            });
            return (None, Some(text));
        }
    };
    let (command_tx, command_rx) =
        mpsc::channel::<TelegramCommand>(provider_telegram::CHANNEL_CAPACITY);
    let provider = TelegramProvider::new(command_tx);
    let wake: provider_telegram::Wake = Arc::new(|| {
        if let Some(waker) = WAKER.get() {
            waker();
        }
    });
    let report_events = events.clone();
    let report_wake = wake.clone();
    let _handle = std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let text = format!("telegram runtime could not start: {error}");
                let _ = report_events.try_send(ProviderEvent::AuthChanged {
                    platform: Platform::Telegram,
                    state: AuthState::Error,
                    detail: Some(text),
                    flow_id: None,
                });
                return;
            }
        };
        runtime.block_on(async move {
            if let Err(error) = provider_telegram::run(config, events, command_rx, wake).await {
                let text = format!("telegram provider stopped: {error}");
                eprintln!("chatmux: {text}");
                let _ = report_events
                    .send(ProviderEvent::AuthChanged {
                        platform: Platform::Telegram,
                        state: AuthState::Error,
                        detail: Some(text),
                        flow_id: None,
                    })
                    .await;
                report_wake();
            }
        });
    });
    (Some(provider), None)
}

/// Starts the Slack worker whenever this build has a developer app identity.
/// A stored OAuth token connects immediately; otherwise the worker waits for
/// the one-click sign-in and the UI shows the sign-in panel. Slack events are
/// plain `MessageReceived`, so the existing `poll` notification gate and live
/// watermark apply unchanged.
fn spawn_slack(events: mpsc::Sender<ProviderEvent>) -> Option<SlackProvider> {
    let app = match SlackAppConfig::load() {
        Ok(app) => app,
        Err(error) => {
            // A baked build serves end users: keep credential names out of the
            // panel and leave the detailed error to the developer's console.
            let text = if SlackAppConfig::has_baked_credentials() {
                String::from("Slack is not ready on this device. Try again later.")
            } else {
                format!("slack setup failed: {error}")
            };
            let _ = events.try_send(ProviderEvent::AuthChanged {
                platform: Platform::Slack,
                state: AuthState::Error,
                detail: Some(text),
                flow_id: None,
            });
            return None;
        }
    };
    let (command_tx, command_rx) = mpsc::channel::<SlackCommand>(provider_slack::CHANNEL_CAPACITY);
    let provider = SlackProvider::new(command_tx);
    let wake: provider_slack::Wake = Arc::new(|| {
        if let Some(waker) = WAKER.get() {
            waker();
        }
    });
    let report_events = events.clone();
    let report_wake = wake.clone();
    let _handle = std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let text = format!("slack runtime could not start: {error}");
                let _ = report_events.try_send(ProviderEvent::AuthChanged {
                    platform: Platform::Slack,
                    state: AuthState::Error,
                    detail: Some(text),
                    flow_id: None,
                });
                report_wake();
                return;
            }
        };
        runtime.block_on(async move {
            if let Err(error) = provider_slack::run(app, events, command_rx, wake).await {
                eprintln!("chatmux: slack provider stopped: {error}");
                let text = error.to_string();
                let _ = report_events
                    .send(ProviderEvent::AuthChanged {
                        platform: Platform::Slack,
                        state: AuthState::Error,
                        detail: Some(text),
                        flow_id: None,
                    })
                    .await;
                report_wake();
            }
        });
    });
    Some(provider)
}

/// Lazily starts the Slack worker (after sign-out the old one has ended).
fn ensure_slack(s: &mut Ui) {
    if s.slack.is_some() {
        return;
    }
    s.slack = spawn_slack(s.events_tx.clone());
}

/// Opens the system browser and starts the loopback OAuth flow.
fn sign_in_slack(s: &mut Ui) {
    s.auth_error = None;
    ensure_slack(s);
    let Some(slack) = s.slack.as_ref() else {
        s.auth_error = Some(String::from("Slack is not set up in this build."));
        return;
    };
    if slack.sign_in().is_err() {
        // The worker ended after sign-out or a fatal error: replace it once.
        s.slack = None;
        ensure_slack(s);
        if let Some(slack) = s.slack.as_ref() {
            let _ = slack.sign_in();
        }
    }
}

/// Sends sign-out; the worker deletes the encrypted token file and ends.
fn sign_out_slack(s: &mut Ui) {
    if let Some(slack) = s.slack.take() {
        let _ = slack.sign_out();
    }
    s.auth_error = None;
    s.slack_auth_detail = Some(String::from("Signed out."));
}

/// Opens the SQLite store. No silent in-memory fallback: a failure is returned
/// so the UI can show it.
fn open_store(dir: &Path) -> Result<Store, String> {
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    Store::open(dir.join("chatmux.sqlite"))
        .map_err(|error| format!("cannot open chatmux.sqlite: {error}"))
}

/// `%APPDATA%\ChatMux` (or the OS equivalent), where the store, settings and
/// the Telegram session live. OS-provided, never a file the user must edit.
fn app_data_dir() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(".chatmux"))
        .join("ChatMux")
}

/// The sidecar's data dir, matching `provider-sidecar`'s `directories` choice.
fn sidecar_data_dir() -> PathBuf {
    directories::ProjectDirs::from("", "", "ChatMux")
        .map(|dirs| dirs.data_local_dir().to_path_buf())
        .unwrap_or_else(app_data_dir)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Mock seed: a few rooms/messages per platform, deterministic for snapshots
// ---------------------------------------------------------------------------

struct SeedMessage {
    id: &'static str,
    body: &'static str,
    from_me: bool,
    status: MessageStatus,
}

struct SeedRoom {
    platform: Platform,
    id: &'static str,
    name: &'static str,
    messages: &'static [SeedMessage],
}

static SEED_ROOMS: &[SeedRoom] = &[
    SeedRoom {
        platform: Platform::Telegram,
        id: "tg-team",
        name: "Team Standup",
        messages: &[
            SeedMessage {
                id: "tg-1",
                body: "Morning all - standup in 10?",
                from_me: false,
                status: MessageStatus::Read,
            },
            SeedMessage {
                id: "tg-2",
                body: "On my way, coffee first.",
                from_me: false,
                status: MessageStatus::Read,
            },
            SeedMessage {
                id: "tg-3",
                body: "I will walk through the rune prototype.",
                from_me: true,
                status: MessageStatus::Read,
            },
        ],
    },
    SeedRoom {
        platform: Platform::Telegram,
        id: "tg-rust",
        name: "Rustacean Lounge",
        messages: &[
            SeedMessage {
                id: "tg-4",
                body: "Borrow checker finally happy.",
                from_me: false,
                status: MessageStatus::Read,
            },
            SeedMessage {
                id: "tg-5",
                body: "No Arc<Mutex> in sight.",
                from_me: true,
                status: MessageStatus::Delivered,
            },
        ],
    },
    SeedRoom {
        platform: Platform::WhatsApp,
        id: "wa-family",
        name: "Family",
        messages: &[
            SeedMessage {
                id: "wa-1",
                body: "Dinner at 7?",
                from_me: false,
                status: MessageStatus::Read,
            },
            SeedMessage {
                id: "wa-2",
                body: "I will bring dessert.",
                from_me: true,
                status: MessageStatus::Read,
            },
        ],
    },
    SeedRoom {
        platform: Platform::WhatsApp,
        id: "wa-plans",
        name: "Weekend Plans",
        messages: &[SeedMessage {
            id: "wa-3",
            body: "Trail starts at 8, bring water.",
            from_me: false,
            status: MessageStatus::Read,
        }],
    },
    SeedRoom {
        platform: Platform::Instagram,
        id: "ig-ana",
        name: "Ana",
        messages: &[
            SeedMessage {
                id: "ig-1",
                body: "That UI screenshot looks clean.",
                from_me: false,
                status: MessageStatus::Read,
            },
            SeedMessage {
                id: "ig-2",
                body: "Thanks! Native GPU, no WebView.",
                from_me: true,
                status: MessageStatus::Delivered,
            },
        ],
    },
    SeedRoom {
        platform: Platform::Messenger,
        id: "msg-jordan",
        name: "Jordan",
        messages: &[
            SeedMessage {
                id: "msg-1",
                body: "Did the native build finish?",
                from_me: false,
                status: MessageStatus::Read,
            },
            SeedMessage {
                id: "msg-2",
                body: "Green gate, no WebView.",
                from_me: true,
                status: MessageStatus::Delivered,
            },
        ],
    },
    SeedRoom {
        platform: Platform::Slack,
        id: "sl-general",
        name: "#general",
        messages: &[
            SeedMessage {
                id: "sl-1",
                body: "Build is green on main.",
                from_me: false,
                status: MessageStatus::Read,
            },
            SeedMessage {
                id: "sl-2",
                body: "Store smoke passed too.",
                from_me: false,
                status: MessageStatus::Read,
            },
        ],
    },
    SeedRoom {
        platform: Platform::Slack,
        id: "sl-incidents",
        name: "#incidents",
        messages: &[SeedMessage {
            id: "sl-3",
            body: "Nothing on fire. Yet.",
            from_me: false,
            status: MessageStatus::Read,
        }],
    },
];

fn auth_for(platform: Platform) -> AuthState {
    match platform {
        Platform::Instagram | Platform::Messenger => AuthState::WaitingForUsername,
        _ => AuthState::Connected,
    }
}

fn seed_events() -> Vec<ProviderEvent> {
    let mut events = Vec::new();
    for platform in [
        Platform::WhatsApp,
        Platform::Instagram,
        Platform::Messenger,
        Platform::Slack,
    ] {
        events.push(ProviderEvent::AuthChanged {
            platform,
            state: auth_for(platform),
            detail: None,
            flow_id: None,
        });
    }
    let mut index: i64 = 0;
    let mut updates = Vec::new();
    for room in SEED_ROOMS {
        // Telegram is served by the real provider, not the mock.
        if room.platform == Platform::Telegram {
            continue;
        }
        events.push(ProviderEvent::RoomUpserted {
            room: Room {
                id: RoomId::new(room.id),
                platform: room.platform,
                name: room.name.to_owned(),
            },
        });
        for seed in room.messages {
            index = index.saturating_add(1);
            let message = UnifiedMessage::new(
                room.platform,
                RoomId::new(room.id),
                MessageId::new(seed.id),
                1_700_000_000_000i64.saturating_add(index.saturating_mul(1_000)),
                seed.from_me,
                MessageContent::Text(seed.body.to_owned()),
            );
            events.push(ProviderEvent::MessageReceived { message });
            // L1: seed statuses above Sending arrive as explicit progress events.
            if seed.status != MessageStatus::Sending {
                updates.push(ProviderEvent::MessageStatusUpdated {
                    platform: room.platform,
                    room_id: RoomId::new(room.id),
                    message_id: MessageId::new(seed.id),
                    status: seed.status,
                });
            }
        }
    }
    events.append(&mut updates);
    events
}

fn seed_state() -> AppState {
    let mut app = AppState::default();
    for event in seed_events() {
        app.reduce(event);
    }
    app
}

fn first_room(app: &AppState, platform: Platform) -> Option<(Platform, RoomId)> {
    app.rooms()
        .find(|room| room.platform == platform)
        .map(|room| (room.platform, room.id.clone()))
}

// ---------------------------------------------------------------------------
// Render: immutable borrow only
// ---------------------------------------------------------------------------

fn view(s: &Ui, cx: &mut Cx<Ui>) -> El {
    let t = tok::theme(cx.system_dark());
    match s.screen {
        Screen::Main => main_view(s, t),
        Screen::Welcome => welcome_view(s, t),
        Screen::Settings => settings_view(s, t),
    }
}

fn main_view(s: &Ui, t: Theme) -> El {
    let mut root = col()
        .key("root")
        .w_full()
        .h_full()
        .system_material(SystemMaterial::Glass)
        .fill(t.bg.alpha(0.94));
    // Persistence failure notice: visible, never a silent downgrade.
    if let Some(error) = s.store_error.as_ref() {
        root = root.child(
            row()
                .key("store-error")
                .w_full()
                .h(30.0)
                .px(12.0)
                .center_y()
                .fill(t.card)
                .child(
                    text(format!("Storage error: {error}"))
                        .font(type_::LABEL)
                        .color(t.text)
                        .truncate(),
                ),
        );
    }
    root.child(
        row()
            .w_full()
            .h_full()
            .child(platform_sidebar(s, t))
            .child(el().w(1.0).h_full().fill(t.separator))
            .child(room_list(s, t))
            .child(el().w(1.0).h_full().fill(t.separator))
            .child(chat_area(s, t)),
    )
}

const ALL_PLATFORMS: [Platform; 5] = [
    Platform::Telegram,
    Platform::WhatsApp,
    Platform::Slack,
    Platform::Instagram,
    Platform::Messenger,
];

fn welcome_view(_s: &Ui, t: Theme) -> El {
    let mut list = col().key("welcome-list").w(620.0).gap(space::S2);
    for platform in ALL_PLATFORMS {
        let action = sign_in_action_label(platform);
        list = list.child(
            row()
                .key(format!("welcome-{}", platform.as_str()))
                .w_full()
                .h(58.0)
                .px(16.0)
                .gap(space::S3)
                .center_y()
                .radius(radius::LG)
                .fill(t.card)
                .border(1.0, t.card_border)
                .child(
                    col()
                        .key(format!("welcome-name-{}", platform.as_str()))
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .gap(2.0)
                        .child(
                            text(platform_label(platform))
                                .font(type_::BODY)
                                .color(t.text),
                        )
                        .child(
                            text(platform_hint(platform))
                                .font(type_::LABEL)
                                .color(t.text_secondary),
                        ),
                )
                .child(
                    row()
                        .key(format!("welcome-signin-{}", platform.as_str()))
                        .role("button")
                        .label(action)
                        .h(34.0)
                        .px(14.0)
                        .center()
                        .radius(radius::MD)
                        .fill(tok::accent(0, true))
                        .hover(t.hover)
                        .on_press(move |s: &mut Ui| begin_sign_in(s, platform))
                        .child(text(action).font(type_::LABEL).color(rune::Color::WHITE)),
                ),
        );
    }
    col()
        .key("welcome-screen")
        .w_full()
        .h_full()
        .system_material(SystemMaterial::Glass)
        .fill(t.bg.alpha(0.94))
        .center()
        .child(
            col()
                .key("welcome-card")
                .w(680.0)
                .padding(28.0)
                .gap(space::S3)
                .radius(radius::LG)
                .fill(t.card)
                .border(1.0, t.card_border)
                .child(text("Welcome to ChatMux").font(type_::TITLE).color(t.text))
                .child(
                    text("Sign in to one or more services. Messages stay on this device.")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                )
                .child(list)
                .child(
                    row()
                        .key("welcome-actions")
                        .w_full()
                        .gap(space::S2)
                        .center_y()
                        .child(
                            row()
                                .key("welcome-settings")
                                .role("button")
                                .label("Settings")
                                .h(32.0)
                                .px(12.0)
                                .center()
                                .radius(radius::MD)
                                .fill(t.bg)
                                .border(1.0, t.card_border)
                                .hover(t.hover)
                                .on_press(|s: &mut Ui| s.screen = Screen::Settings)
                                .child(text("Settings").font(type_::LABEL).color(t.text_secondary)),
                        )
                        .child(el().grow(1.0))
                        .child(
                            row()
                                .key("welcome-skip")
                                .role("button")
                                .label("Skip for now")
                                .h(32.0)
                                .px(12.0)
                                .center()
                                .radius(radius::MD)
                                .hover(t.hover)
                                .on_press(skip_welcome)
                                .child(
                                    text("Skip for now")
                                        .font(type_::LABEL)
                                        .color(t.text_secondary),
                                ),
                        ),
                ),
        )
}

fn settings_view(s: &Ui, t: Theme) -> El {
    let mut body = col()
        .key("settings-body")
        .w(720.0)
        .h_full()
        .min_h(0.0)
        .gap(space::S2)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });

    let mut accounts = col()
        .key("settings-accounts")
        .w_full()
        .padding(12.0)
        .gap(space::S2)
        .radius(radius::LG)
        .fill(t.card)
        .border(1.0, t.card_border)
        .child(text("Accounts").font(type_::TITLE).color(t.text));
    for platform in ALL_PLATFORMS {
        let connected = s.app.auth_state(platform) == AuthState::Connected;
        let status = if connected {
            "Signed in on this device"
        } else {
            "Not signed in"
        };
        accounts = accounts.child(
            row()
                .key(format!("settings-account-{}", platform.as_str()))
                .w_full()
                .h(38.0)
                .gap(space::S2)
                .center_y()
                .child(
                    col()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .gap(1.0)
                        .child(
                            text(platform_label(platform))
                                .font(type_::BODY)
                                .color(t.text),
                        )
                        .child(
                            text(status.to_owned())
                                .font(type_::LABEL)
                                .color(t.text_secondary),
                        ),
                )
                .child(
                    row()
                        .key(format!("settings-remove-{}", platform.as_str()))
                        .role("button")
                        .label("Remove data")
                        .h(30.0)
                        .px(12.0)
                        .center()
                        .radius(radius::MD)
                        .fill(t.card)
                        .border(1.0, t.card_border)
                        .hover(t.hover)
                        .on_press(move |s: &mut Ui| s.purge_confirm = Some(platform))
                        .child(
                            text("Remove data")
                                .font(type_::LABEL)
                                .color(t.text_secondary),
                        ),
                )
                .child(
                    row()
                        .key(format!("settings-action-{}", platform.as_str()))
                        .role("button")
                        .label(if connected { "Sign out" } else { "Sign in" })
                        .h(30.0)
                        .px(12.0)
                        .center()
                        .radius(radius::MD)
                        .fill(if connected {
                            t.bg
                        } else {
                            tok::accent(0, true)
                        })
                        .hover(t.hover)
                        .on_press(move |s: &mut Ui| {
                            if s.app.auth_state(platform) == AuthState::Connected {
                                sign_out_platform(s, platform);
                            } else {
                                begin_sign_in(s, platform);
                            }
                        })
                        .child(
                            text(if connected { "Sign out" } else { "Sign in" })
                                .font(type_::LABEL)
                                .color(if connected {
                                    t.text_secondary
                                } else {
                                    rune::Color::WHITE
                                }),
                        ),
                ),
        );
        if s.purge_confirm == Some(platform) {
            accounts = accounts.child(
                row()
                    .key(format!("settings-confirm-{}", platform.as_str()))
                    .w_full()
                    .padding(8.0)
                    .gap(space::S2)
                    .center_y()
                    .radius(radius::MD)
                    .fill(tok::accent(2, true).alpha(0.15))
                    .child(
                        text(format!(
                            "Delete every {} room and message on this device?",
                            platform_label(platform)
                        ))
                        .font(type_::LABEL)
                        .color(tok::accent(2, true))
                        .wrap(),
                    )
                    .child(el().grow(1.0))
                    .child(
                        row()
                            .key(format!("settings-confirm-delete-{}", platform.as_str()))
                            .role("button")
                            .label("Delete")
                            .h(28.0)
                            .px(10.0)
                            .center()
                            .radius(radius::MD)
                            .fill(tok::accent(2, true))
                            .on_press(move |s: &mut Ui| remove_platform_data(s, platform))
                            .child(text("Delete").font(type_::LABEL).color(rune::Color::WHITE)),
                    )
                    .child(
                        row()
                            .key(format!("settings-confirm-cancel-{}", platform.as_str()))
                            .role("button")
                            .label("Cancel")
                            .h(28.0)
                            .px(10.0)
                            .center()
                            .radius(radius::MD)
                            .fill(t.card)
                            .on_press(|s: &mut Ui| s.purge_confirm = None)
                            .child(text("Cancel").font(type_::LABEL).color(t.text_secondary)),
                    ),
            );
        }
    }
    body = body.child(accounts);

    let mut notifications = col()
        .key("settings-notifications")
        .w_full()
        .padding(12.0)
        .gap(space::S2)
        .radius(radius::LG)
        .fill(t.card)
        .border(1.0, t.card_border)
        .child(text("Notifications").font(type_::TITLE).color(t.text));
    notifications = notifications
        .child(setting_toggle(
            "settings-toggle-notifications",
            "Desktop notifications",
            "Show a native toast for new messages.",
            s.settings.notifications,
            t,
            toggle_notifications,
        ))
        .child(setting_toggle(
            "settings-toggle-previews",
            "Message previews",
            "Off shows the sender only, never the message body.",
            s.settings.previews,
            t,
            toggle_previews,
        ));
    body = body.child(notifications);

    body = body.child(
        col()
            .key("settings-general")
            .w_full()
            .padding(12.0)
            .gap(space::S2)
            .radius(radius::LG)
            .fill(t.card)
            .border(1.0, t.card_border)
            .child(text("General").font(type_::TITLE).color(t.text))
            .child(setting_toggle(
                "settings-toggle-start-minimized",
                "Start minimized to tray",
                "Open without a window; use the tray icon to show ChatMux.",
                s.settings.start_minimized,
                t,
                toggle_start_minimized,
            )),
    );

    body = body.child(
        col()
            .key("settings-data")
            .w_full()
            .padding(12.0)
            .gap(space::S2)
            .radius(radius::LG)
            .fill(t.card)
            .border(1.0, t.card_border)
            .child(text("Data location").font(type_::TITLE).color(t.text))
            .child(data_path_row(
                "settings-open-app-folder",
                "App data (settings, database, Telegram session)",
                &s.data_dir,
                t,
                open_data_folder,
            ))
            .child(data_path_row(
                "settings-open-sidecar-folder",
                "Sidecar data (WhatsApp, Instagram, Messenger)",
                &s.sidecar_dir,
                t,
                open_sidecar_folder,
            )),
    );

    body = body.child(
        col()
            .key("settings-about")
            .w_full()
            .padding(12.0)
            .gap(2.0)
            .radius(radius::LG)
            .fill(t.card)
            .border(1.0, t.card_border)
            .child(text("About").font(type_::TITLE).color(t.text))
            .child(
                text(format!("ChatMux {}", env!("CARGO_PKG_VERSION")))
                    .font(type_::LABEL)
                    .color(t.text)
                    .key("settings-version"),
            )
            .child(
                text(format!("Laws proven: {}", laws_proven()))
                    .font(type_::LABEL)
                    .color(t.text_secondary)
                    .key("settings-laws"),
            ),
    );

    col()
        .key("settings-screen")
        .w_full()
        .h_full()
        .system_material(SystemMaterial::Glass)
        .fill(t.bg.alpha(0.94))
        .child(
            row()
                .key("settings-header")
                .w_full()
                .h(58.0)
                .px(16.0)
                .gap(space::S2)
                .center_y()
                .fill(t.card.alpha(0.4))
                .child(
                    row()
                        .key("settings-back")
                        .role("button")
                        .label("Back")
                        .h(30.0)
                        .px(12.0)
                        .center()
                        .radius(radius::MD)
                        .hover(t.hover)
                        .on_press(|s: &mut Ui| s.screen = Screen::Main)
                        .child(text("Back").font(type_::LABEL).color(t.text_secondary)),
                )
                .child(text("Settings").font(type_::TITLE).color(t.text)),
        )
        .child(el().w_full().h(1.0).fill(t.separator))
        .child(
            row()
                .key("settings-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(col().grow(1.0).h_full())
                .child(body)
                .child(col().grow(1.0).h_full()),
        )
}

fn setting_toggle(
    key: &'static str,
    title: &'static str,
    hint: &'static str,
    value: bool,
    t: Theme,
    action: fn(&mut Ui),
) -> El {
    row()
        .key(key)
        .w_full()
        .h(44.0)
        .gap(space::S2)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(1.0)
                .child(text(title).font(type_::BODY).color(t.text))
                .child(
                    text(hint.to_owned())
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                ),
        )
        .child(
            row()
                .key(format!("{key}-value"))
                .role("button")
                .label(if value { "On" } else { "Off" })
                .h(28.0)
                .px(12.0)
                .center()
                .radius(radius::MD)
                .fill(if value { tok::accent(0, true) } else { t.bg })
                .border(1.0, t.card_border)
                .hover(t.hover)
                .on_press(action)
                .child(
                    text(if value { "On" } else { "Off" })
                        .font(type_::LABEL)
                        .color(if value {
                            rune::Color::WHITE
                        } else {
                            t.text_secondary
                        }),
                ),
        )
}

fn platform_hint(platform: Platform) -> &'static str {
    match platform {
        Platform::Telegram => "Phone number and login code",
        Platform::WhatsApp => "Scan a QR code with your phone",
        Platform::Slack => "One click in your browser",
        Platform::Instagram => "Password or browser cookies",
        Platform::Messenger => "Password or browser cookies",
    }
}

fn sign_in_action_label(platform: Platform) -> &'static str {
    match platform {
        Platform::Telegram => "Sign in with phone",
        Platform::WhatsApp => "Link with QR code",
        Platform::Slack => "Sign in with Slack",
        Platform::Instagram => "Sign in to Instagram",
        Platform::Messenger => "Sign in to Messenger",
    }
}

fn begin_sign_in(s: &mut Ui, platform: Platform) {
    s.screen = Screen::Main;
    s.active = platform;
    s.selected = None;
    match platform {
        Platform::Telegram => {}
        Platform::WhatsApp => ensure_whatsapp(s),
        Platform::Instagram => ensure_instagram(s),
        Platform::Messenger => ensure_messenger(s),
        Platform::Slack => {
            ensure_slack(s);
            if let Some(slack) = s.slack.as_ref() {
                let _ = slack.sign_in();
            }
        }
    }
}

fn sign_out_platform(s: &mut Ui, platform: Platform) {
    match platform {
        Platform::Telegram => {
            s.telegram = None;
            remove_file(&s.data_dir.join("telegram.session"));
        }
        Platform::WhatsApp => {
            if let Some(provider) = s.whatsapp.take() {
                provider.stop();
            }
            let dir = sidecar_data_dir();
            for name in ["whatsapp.db", "whatsapp.db-wal", "whatsapp.db-shm"] {
                remove_file(&dir.join(name));
            }
        }
        Platform::Instagram => {
            if let Some(provider) = s.instagram.take() {
                provider.stop();
            }
            remove_file(&sidecar_data_dir().join("instagram.cookies"));
        }
        Platform::Messenger => {
            if let Some(provider) = s.messenger.take() {
                provider.stop();
            }
            remove_file(&sidecar_data_dir().join("messenger.cookies"));
        }
        // Slack deletes its encrypted token file and stops the worker.
        Platform::Slack => sign_out_slack(s),
    }
    s.live_since.remove(&platform);
    s.app.reduce(ProviderEvent::AuthChanged {
        platform,
        state: AuthState::Disconnected,
        detail: None,
        flow_id: None,
    });
    s.screen = if welcome_start(s.settings.welcome_done, any_connected(&s.app)) {
        Screen::Welcome
    } else {
        Screen::Main
    };
}

fn any_connected(app: &AppState) -> bool {
    ALL_PLATFORMS
        .iter()
        .any(|platform| app.auth_state(*platform) == AuthState::Connected)
}

/// Settings > Remove data: purge that platform's SQLite rows (transaction, FTS
/// included), sign it out, then clear its rooms/messages/unread in the model.
fn remove_platform_data(s: &mut Ui, platform: Platform) {
    if let Some(store) = s.store.as_ref()
        && let Err(error) = store.purge_platform(platform)
    {
        s.store_error = Some(format!("remove data failed: {error}"));
        s.purge_confirm = None;
        return;
    }
    sign_out_platform(s, platform);
    s.app.reduce(AppAction::PlatformPurged { platform });
    if s.selected.as_ref().is_some_and(|(p, _)| *p == platform) {
        s.selected = None;
    }
    s.purge_confirm = None;
    s.screen = Screen::Settings;
}

fn remove_file(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => eprintln!("chatmux: cannot remove {}: {error}", path.display()),
    }
}

fn save_settings(s: &mut Ui) {
    if let Err(error) = s.settings.save(&s.settings_path) {
        s.store_error = Some(format!("settings save failed: {error}"));
    }
}

fn skip_welcome(s: &mut Ui) {
    if !s.settings.welcome_done {
        s.settings.welcome_done = true;
        save_settings(s);
    }
    s.screen = Screen::Main;
}

fn toggle_notifications(s: &mut Ui) {
    s.settings.notifications = !s.settings.notifications;
    save_settings(s);
}

fn toggle_previews(s: &mut Ui) {
    s.settings.previews = !s.settings.previews;
    save_settings(s);
}

fn toggle_start_minimized(s: &mut Ui) {
    s.settings.start_minimized = !s.settings.start_minimized;
    save_settings(s);
}

fn open_data_folder(s: &mut Ui) {
    let path = s.data_dir.clone();
    if let Err(error) = std::fs::create_dir_all(&path) {
        s.store_error = Some(format!("cannot create {}: {error}", path.display()));
        return;
    }
    let _ = open_path(&path);
}

fn open_sidecar_folder(s: &mut Ui) {
    let path = s.sidecar_dir.clone();
    if let Err(error) = std::fs::create_dir_all(&path) {
        s.store_error = Some(format!("cannot create {}: {error}", path.display()));
        return;
    }
    let _ = open_path(&path);
}

fn data_path_row(
    key: &'static str,
    label: &'static str,
    path: &Path,
    t: Theme,
    action: fn(&mut Ui),
) -> El {
    row()
        .key(key)
        .w_full()
        .gap(space::S2)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(1.0)
                .child(text(label).font(type_::LABEL).color(t.text))
                .child(
                    text(path.display().to_string())
                        .font(type_::LABEL)
                        .color(t.text_secondary)
                        .truncate(),
                ),
        )
        .child(
            row()
                .key(format!("{key}-open"))
                .role("button")
                .label("Open")
                .h(28.0)
                .px(10.0)
                .center()
                .radius(radius::MD)
                .fill(t.bg)
                .border(1.0, t.card_border)
                .hover(t.hover)
                .on_press(action)
                .child(text("Open").font(type_::LABEL).color(t.text_secondary)),
        )
}

fn open_path(path: &Path) -> std::io::Result<()> {
    let mut command = if cfg!(windows) {
        std::process::Command::new("explorer")
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else {
        std::process::Command::new("xdg-open")
    };
    command.arg(path).spawn().map(|_| ())
}

/// Number of declared laws, read from the spec at build time. Every one has a
/// proof in `spec/PROOF.bend`; the gate fails if any is missing.
fn laws_proven() -> usize {
    include_str!("../../../spec/LAWS.bend")
        .lines()
        .filter(|line| line.trim_start().starts_with("law "))
        .count()
}

fn platform_sidebar(s: &Ui, t: Theme) -> El {
    let mut sidebar = col()
        .key("platforms")
        .w(184.0)
        .h_full()
        .px(space::S3)
        .py(16.0)
        .gap(space::S2)
        .fill(t.card.alpha(0.55));
    sidebar = sidebar.child(
        row()
            .h(34.0)
            .px(space::S2)
            .center_y()
            .child(text("ChatMux").font(type_::TITLE).color(t.text)),
    );
    for platform in [
        Platform::Telegram,
        Platform::WhatsApp,
        Platform::Instagram,
        Platform::Messenger,
        Platform::Slack,
    ] {
        let active = s.active == platform;
        let state = s.app.auth_state(platform);
        sidebar = sidebar.child(
            row()
                .key(format!("platform-{}", platform.as_str()))
                .h(38.0)
                .px(space::S2)
                .gap(space::S2)
                .center_y()
                .radius(radius::MD)
                .fill(if active { t.hover } else { t.card.alpha(0.0) })
                .hover(t.hover)
                .on_press(move |s: &mut Ui| match first_room(&s.app, platform) {
                    Some((platform, room_id)) => open_room(s, platform, room_id),
                    None => {
                        s.active = platform;
                        s.selected = None;
                        s.screen = Screen::Main;
                        if platform == Platform::WhatsApp {
                            ensure_whatsapp(s);
                        }
                        if platform == Platform::Instagram {
                            ensure_instagram(s);
                        }
                        if platform == Platform::Messenger {
                            ensure_messenger(s);
                        }
                    }
                })
                .child(el().size(8.0, 8.0).radius(4.0).fill(auth_color(state, t)))
                .child(
                    text(platform_label(platform))
                        .font(type_::BODY)
                        .color(if active { t.text } else { t.text_secondary }),
                ),
        );
    }
    sidebar = sidebar.child(el().grow(1.0));
    sidebar.child(
        row()
            .key("open-settings")
            .role("button")
            .label("Settings")
            .h(34.0)
            .px(space::S2)
            .gap(space::S2)
            .center_y()
            .radius(radius::MD)
            .hover(t.hover)
            .on_press(|s: &mut Ui| s.screen = Screen::Settings)
            .child(text("Settings").font(type_::LABEL).color(t.text_secondary)),
    )
}

fn room_list(s: &Ui, t: Theme) -> El {
    let rooms: Vec<Room> = s
        .app
        .rooms()
        .filter(|room| room.platform == s.active)
        .cloned()
        .collect();
    let mut list = col()
        .key("rooms")
        .w(272.0)
        .h_full()
        .fill(t.card.alpha(0.35))
        .child(
            col()
                .key("rooms-title")
                .w_full()
                .px(16.0)
                .py(16.0)
                .gap(2.0)
                .child(
                    text(platform_label(s.active))
                        .font(type_::TITLE)
                        .color(t.text),
                )
                .child(
                    text(format!("{} rooms", rooms.len()))
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                ),
        );
    list = list.child(search_box(s, t));
    let body = if !s.search_query.is_empty() {
        search_results(s, t)
    } else if rooms.is_empty() {
        empty_hint("No rooms on this platform", t)
    } else {
        let keys = rooms.clone();
        let rows = rooms;
        col()
            .key("room-rows")
            .w_full()
            .px(space::S2)
            .py(space::S2)
            .gap(2.0)
            .growth(GrowthSpec::default())
            .virtual_rows(
                rows.len(),
                56.0,
                move |_s: &Ui, i| {
                    keys.get(i).map_or(Cow::Borrowed("room"), |room| {
                        Cow::Owned(room.id.to_string())
                    })
                },
                move |s: &Ui, i| {
                    let Some(room) = rows.get(i) else {
                        return el();
                    };
                    room_row(s, room, t)
                },
            )
    };
    list = list.child(
        col()
            .key("rooms-scroll")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .child(body),
    );
    list
}

fn search_box(s: &Ui, t: Theme) -> El {
    col()
        .key("search-box")
        .w_full()
        .px(space::S2)
        .pb(space::S2)
        .gap(space::S2)
        .child(
            el().key("search-shell")
                .w_full()
                .h(34.0)
                .px(space::S2)
                .center_y()
                .radius(radius::MD)
                .fill(t.bg)
                .border(1.0, t.card_border)
                .child(
                    text_input(&s.search, type_::BODY)
                        .key("search-input")
                        .w_full()
                        .single_line()
                        .label("Search all chats")
                        .color(t.text)
                        .on_edit(|s: &mut Ui| &mut s.search)
                        .on_submit(|s: &mut Ui, _tx| run_search(s)),
                ),
        )
        .child(
            row()
                .key("search-actions")
                .w_full()
                .gap(space::S2)
                .center_y()
                .child(
                    row()
                        .key("search-go")
                        .role("button")
                        .label("Search")
                        .h(30.0)
                        .px(12.0)
                        .center()
                        .radius(radius::MD)
                        .fill(tok::accent(0, true))
                        .hover(t.hover)
                        .on_press(run_search)
                        .child(text("Search").font(type_::LABEL).color(rune::Color::WHITE)),
                )
                .child(
                    row()
                        .key("mute-toggle")
                        .role("button")
                        .label(if s.muted { "Unmute" } else { "Mute" })
                        .h(30.0)
                        .px(12.0)
                        .center()
                        .radius(radius::MD)
                        .fill(t.card)
                        .hover(t.hover)
                        .on_press(|s: &mut Ui| s.muted = !s.muted)
                        .child(
                            text(if s.muted { "Unmute" } else { "Mute" })
                                .font(type_::LABEL)
                                .color(t.text_secondary),
                        ),
                ),
        )
}

fn search_results(s: &Ui, t: Theme) -> El {
    let mut list = col()
        .key("search-results")
        .w_full()
        .px(space::S2)
        .py(space::S2)
        .gap(2.0);
    if let Some(error) = s.search_error.as_ref() {
        list = list.child(
            text(error.clone())
                .font(type_::LABEL)
                .color(t.text_secondary)
                .wrap(),
        );
    } else if s.search_hits.is_empty() {
        return list.child(empty_hint("No matches", t));
    }
    for hit in &s.search_hits {
        list = list.child(search_hit_row(s, hit, t));
    }
    if !s.search_done {
        list = list.child(
            row()
                .key("search-more")
                .role("button")
                .label("Load more")
                .w_full()
                .h(32.0)
                .center()
                .radius(radius::MD)
                .fill(t.card)
                .hover(t.hover)
                .on_press(load_search_page)
                .child(text("Load more").font(type_::LABEL).color(t.text)),
        );
    }
    list
}

fn search_hit_row(s: &Ui, hit: &UnifiedMessage, t: Theme) -> El {
    let room_name = s
        .app
        .rooms()
        .find(|room| room.platform == hit.platform() && room.id.as_str() == hit.room_id().as_str())
        .map_or_else(|| hit.room_id().to_string(), |room| room.name.clone());
    let platform = hit.platform();
    let room_id = hit.room_id().clone();
    let message_id = hit.id().clone();
    let target = hit.clone();
    let title = format!("{} - {}", platform_label(platform), room_name);
    let body = content_text(hit.content());
    row()
        .key(format!("hit-{}", hit.id()))
        .w_full()
        .h(56.0)
        .px(space::S3)
        .gap(space::S2)
        .center_y()
        .radius(radius::MD)
        .fill(t.card.alpha(0.0))
        .hover(t.hover)
        .on_press_tx(move |s: &mut Ui, tx| {
            s.highlight = Some(message_id.clone());
            open_room(s, platform, room_id.clone());
            // An old hit sits outside the 200-message window: load its page
            // through the reducer before asking the view to reveal it.
            ensure_message_loaded(s, platform, &room_id, &target);
            tx.scroll_into_view(format!("msg-{}", message_id));
        })
        .child(
            col()
                .key("hit-copy")
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(title)
                        .font(type_::LABEL)
                        .color(t.text_secondary)
                        .truncate(),
                )
                .child(
                    text(body)
                        .font(TextStyle::new(13.0, 520.0))
                        .color(t.text)
                        .truncate(),
                ),
        )
}

fn room_row(s: &Ui, room: &Room, t: Theme) -> El {
    let picked = s.selected.as_ref().is_some_and(|(platform, id)| {
        *platform == room.platform && id.as_str() == room.id.as_str()
    });
    let unread = s.app.unread_count(room.platform, &room.id);
    let preview = s
        .app
        .room(room.platform, &room.id)
        .and_then(|state| state.messages().last())
        .map(|message| content_text(message.content()))
        .unwrap_or_default();
    let platform = room.platform;
    let room_id = room.id.clone();
    row()
        .key(format!("room-{}", room.id))
        .w_full()
        .h(54.0)
        .px(space::S3)
        .gap(space::S2)
        .center_y()
        .radius(radius::MD)
        .fill(if picked { t.hover } else { t.card.alpha(0.0) })
        .hover(t.hover)
        .on_press(move |s: &mut Ui| open_room(s, platform, room_id.clone()))
        .child(
            col()
                .key("room-copy")
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(room.name.clone())
                        .font(TextStyle::new(13.0, 560.0))
                        .color(t.text)
                        .truncate(),
                )
                .child(
                    text(preview)
                        .font(type_::LABEL)
                        .color(t.text_secondary)
                        .truncate(),
                ),
        )
        .child(if unread > 0 {
            row()
                .key("unread")
                .h(18.0)
                .px(6.0)
                .center()
                .radius(9.0)
                .fill(tok::accent(0, true))
                .child(
                    text(unread.to_string())
                        .font(TextStyle::new(10.0, 600.0))
                        .color(rune::Color::WHITE),
                )
        } else {
            el()
        })
}

fn ensure_whatsapp(s: &mut Ui) {
    let existing = s.whatsapp.as_ref().map(WhatsAppProvider::phase);
    // Mirrors `should_attach`: a Stopped/missing supervisor is replaced so
    // selecting WhatsApp again is a real retry; a Running/Backoff one is kept.
    if !provider_sidecar::should_attach(existing) {
        return;
    }
    s.whatsapp = None;
    let config = match SidecarConfig::resolve_embedded(SIDECAR_IMAGE) {
        Ok(config) => config,
        Err(error) => {
            report_whatsapp_error(s, &format!("whatsapp sidecar: {error}"));
            return;
        }
    };
    let data_dir = config.data_dir.clone();
    let wake: provider_sidecar::Wake = Arc::new(|| {
        if let Some(waker) = WAKER.get() {
            waker();
        }
    });
    match provider_sidecar::spawn(config, s.events_tx.clone(), wake) {
        Ok(provider) => {
            if let Err(error) = provider.start(&data_dir) {
                report_whatsapp_error(s, &format!("whatsapp sidecar start: {error}"));
            }
            s.whatsapp = Some(provider);
        }
        Err(error) => report_whatsapp_error(s, &format!("whatsapp sidecar: {error}")),
    }
}

fn ensure_instagram(s: &mut Ui) {
    let existing = s.instagram.as_ref().map(InstagramProvider::phase);
    // Same supervisor rule as WhatsApp: a Stopped/missing one is replaced, a
    // Running/Backoff one is kept.
    if !provider_sidecar::should_attach(existing) {
        return;
    }
    s.instagram = None;
    let config = match SidecarConfig::resolve_embedded(SIDECAR_IMAGE) {
        Ok(config) => config,
        Err(error) => {
            report_sidecar_error(
                s,
                Platform::Instagram,
                &format!("instagram sidecar: {error}"),
            );
            return;
        }
    };
    let wake: provider_sidecar::Wake = Arc::new(|| {
        if let Some(waker) = WAKER.get() {
            waker();
        }
    });
    match provider_sidecar::spawn_instagram(config, s.events_tx.clone(), wake) {
        Ok(provider) => {
            if let Err(error) = provider.start_from_store() {
                report_sidecar_error(
                    s,
                    Platform::Instagram,
                    &format!("instagram sidecar start: {error}"),
                );
            }
            s.instagram = Some(provider);
        }
        Err(error) => report_sidecar_error(
            s,
            Platform::Instagram,
            &format!("instagram sidecar: {error}"),
        ),
    }
}

fn ensure_messenger(s: &mut Ui) {
    let existing = s.messenger.as_ref().map(MessengerProvider::phase);
    if !provider_sidecar::should_attach(existing) {
        return;
    }
    s.messenger = None;
    let config = match SidecarConfig::resolve_embedded(SIDECAR_IMAGE) {
        Ok(config) => config,
        Err(error) => {
            report_sidecar_error(
                s,
                Platform::Messenger,
                &format!("messenger sidecar: {error}"),
            );
            return;
        }
    };
    let wake: provider_sidecar::Wake = Arc::new(|| {
        if let Some(waker) = WAKER.get() {
            waker();
        }
    });
    match provider_sidecar::spawn_messenger(config, s.events_tx.clone(), wake) {
        Ok(provider) => {
            if let Err(error) = provider.start_from_store() {
                report_sidecar_error(
                    s,
                    Platform::Messenger,
                    &format!("messenger sidecar start: {error}"),
                );
            }
            s.messenger = Some(provider);
        }
        Err(error) => report_sidecar_error(
            s,
            Platform::Messenger,
            &format!("messenger sidecar: {error}"),
        ),
    }
}

fn report_whatsapp_error(s: &Ui, text: &str) {
    report_sidecar_error(s, Platform::WhatsApp, text);
}

fn report_sidecar_error(s: &Ui, platform: Platform, text: &str) {
    eprintln!("chatmux: {text}");
    let _ = s.events_tx.try_send(ProviderEvent::AuthChanged {
        platform,
        state: AuthState::Error,
        detail: Some(text.to_owned()),
        flow_id: None,
    });
}

fn send_auth_error(s: &Ui, platform: Platform, text: &str) {
    let _ = s.events_tx.try_send(ProviderEvent::AuthChanged {
        platform,
        state: AuthState::Error,
        detail: Some(text.to_owned()),
        flow_id: None,
    });
}

fn whatsapp_auth_area(s: &Ui, t: Theme) -> El {
    let state = s.app.auth_state(Platform::WhatsApp);
    let (title, hint) = match state {
        AuthState::WaitingForQr => (
            "Link WhatsApp",
            "Scan this code with WhatsApp on your phone: Linked devices, then Link a device.",
        ),
        AuthState::Error => (
            "WhatsApp sign-in error",
            s.auth_error
                .as_deref()
                .unwrap_or("The WhatsApp sidecar could not start."),
        ),
        AuthState::Disconnected => (
            "WhatsApp disconnected",
            "The sidecar reconnects with backoff. Select WhatsApp again to retry now.",
        ),
        AuthState::Connected => ("WhatsApp", "Connected."),
        _ => ("WhatsApp", "Waiting for the sidecar."),
    };
    let mut content = col().key("wa-auth-content").gap(space::S3).center();
    if let Some(qr) = s.wa_qr.as_ref() {
        match QrCode::encode_text(qr, QrCodeEcc::Medium) {
            Ok(code) => content = content.child(qr_grid(&code)),
            Err(_) => {
                content = content.child(
                    text("QR payload could not be encoded")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                );
            }
        }
    } else if state == AuthState::WaitingForQr {
        content = content.child(
            text("Fetching QR code...")
                .font(type_::LABEL)
                .color(t.text_secondary),
        );
    }
    col()
        .key("chat")
        .h_full()
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .fill(t.bg.alpha(0.25))
        .child(
            row()
                .key("auth-header")
                .w_full()
                .h(58.0)
                .px(16.0)
                .center_y()
                .fill(t.card.alpha(0.4))
                .child(text("WhatsApp").font(type_::TITLE).color(t.text)),
        )
        .child(el().w_full().h(1.0).fill(t.separator))
        .child(
            col().w_full().grow(1.0).center().child(
                col()
                    .key("wa-auth-panel")
                    .w(440.0)
                    .padding(16.0)
                    .gap(space::S3)
                    .radius(radius::LG)
                    .fill(t.card)
                    .border(1.0, t.card_border)
                    .center()
                    .child(text(title.to_owned()).font(type_::TITLE).color(t.text))
                    .child(
                        text(hint.to_owned())
                            .font(type_::LABEL)
                            .color(t.text_secondary)
                            .wrap(),
                    )
                    .child(content),
            ),
        )
}

fn meta_detail_text(detail: Option<&str>) -> Option<String> {
    let detail = detail?;
    Some(match detail {
        "challenge:totp" => String::from("Enter the 6-digit code from your authenticator app."),
        "challenge:sms" => String::from("Enter the SMS code Meta sent to your phone."),
        "challenge:whatsapp" => String::from("Enter the WhatsApp code Meta sent you."),
        "challenge:email" => String::from("Enter the code Meta sent to your email."),
        "challenge:approve" => String::from(
            "Approve this sign-in in the official app on another device. This panel polls until it completes.",
        ),
        "bad_credentials" | "wrong_password" => String::from(
            "That username or password was rejected. Nothing was retried automatically; edit the fields and try again.",
        ),
        "unsupported" => String::from(
            "Meta requires a captcha, passkey or checkpoint this client cannot complete. Use the guided cookie fallback below.",
        ),
        "network" => String::from("The connection failed. Check your network and try again."),
        value if value.starts_with("rate_limited") => {
            let seconds = value.strip_prefix("rate_limited:").unwrap_or("60");
            format!(
                "Meta is rate-limiting login attempts. Wait {seconds} seconds before trying again; nothing is retried automatically."
            )
        }
        _ => detail.to_owned(),
    })
}

fn meta_auth_area(s: &Ui, t: Theme, platform: Platform) -> El {
    let state = s.app.auth_state(platform);
    let label = platform_label(platform);
    let detail = meta_detail_text(s.auth_detail.as_deref());
    let cookie_view = matches!(state, AuthState::WaitingForCookies)
        || (state == AuthState::Error && s.auth_cookie_mode)
        || (state == AuthState::Error
            && s.auth_detail
                .as_deref()
                .is_some_and(|value| value == "unsupported"));
    let approve =
        state == AuthState::WaitingForCode && s.auth_detail.as_deref() == Some("challenge:approve");
    let code_view = state == AuthState::WaitingForCode && !approve;
    let submitting = state == AuthState::Submitting;
    let (title, hint) = match state {
        AuthState::WaitingForUsername => (
            "Sign in with your password",
            "Enter the username/email and password for this account. The password is used once, zeroized, and never stored.",
        ),
        AuthState::WaitingForPassword => (
            "Enter your password",
            "The password is used once, zeroized, and never stored.",
        ),
        AuthState::WaitingForCode => (
            "Two-factor verification",
            "Finish the challenge Meta asked for. A wrong code is not retried automatically.",
        ),
        AuthState::WaitingForCookies => (
            "Import session cookies",
            "Paste a Cookie header, cookies.txt, a JSON export, or a Copy as cURL command. Files are never read from your browser profile.",
        ),
        AuthState::Submitting => (
            "Signing in",
            "Contacting Meta; this may take a few seconds.",
        ),
        AuthState::Error => (
            "Sign-in failed",
            "Review the reason below. The password is never retried automatically.",
        ),
        AuthState::Disconnected => (
            "Reconnect",
            "The sidecar reconnects with backoff. Enter your password to sign in again.",
        ),
        AuthState::Connected => (label, "Connected."),
        _ => (label, "Waiting for the sidecar."),
    };
    let mut panel = col()
        .key(format!("{}-auth-panel", platform.as_str()))
        .w(440.0)
        .padding(16.0)
        .gap(space::S3)
        .radius(radius::LG)
        .fill(t.card)
        .border(1.0, t.card_border)
        .child(text(title.to_owned()).font(type_::TITLE).color(t.text))
        .child(
            text(hint.to_owned())
                .font(type_::LABEL)
                .color(t.text_secondary)
                .wrap(),
        )
        .child(
            row()
                .key(format!("{}-tos-warning", platform.as_str()))
                .w_full()
                .padding(10.0)
                .radius(radius::MD)
                .fill(tok::accent(2, true).alpha(0.15))
                .child(
                    text("Unofficial client: Meta may flag, rate-limit or ban accounts using it. Enable 2FA and use a dedicated account.")
                        .font(type_::LABEL)
                        .color(tok::accent(2, true))
                        .wrap(),
                ),
        );
    if let Some(detail) = detail {
        panel = panel.child(
            text(detail)
                .font(type_::LABEL)
                .color(tok::accent(2, true))
                .wrap(),
        );
    }
    if let Some(until) = s.meta_cooldown.get(&platform).copied()
        && !provider_sidecar::meta_retry_allowed(now_ms(), until)
    {
        let seconds = until.saturating_sub(now_ms()).saturating_add(999) / 1000;
        panel = panel.child(
            text(format!("Retry available in {seconds}s."))
                .font(type_::LABEL)
                .color(t.text_secondary),
        );
    }
    if submitting {
        panel = panel.child(
            text("Waiting for Meta...")
                .font(type_::LABEL)
                .color(t.text_secondary),
        );
    } else if approve {
        panel = panel.child(
            text("Waiting for approval on your other device...")
                .font(type_::LABEL)
                .color(t.text_secondary),
        );
    } else if code_view {
        panel = panel
            .child(
                el().key(format!("{}-code-shell", platform.as_str()))
                    .w_full()
                    .h(38.0)
                    .px(space::S3)
                    .center_y()
                    .radius(radius::MD)
                    .fill(t.bg)
                    .border(1.0, t.card_border)
                    .child(
                        text_input(&s.auth_input, type_::BODY)
                            .key(format!("{}-code-input", platform.as_str()))
                            .w_full()
                            .single_line()
                            .secure()
                            .label("Verification code")
                            .color(t.text)
                            .on_edit(|s: &mut Ui| &mut s.auth_input)
                            .on_submit(|s: &mut Ui, _tx| submit_auth(s)),
                    ),
            )
            .child(meta_submit_button(platform, "Submit code", t, true));
    } else if cookie_view {
        panel = panel
            .child(
                text("Required cookies: Instagram sessionid, csrftoken, ds_user_id; Messenger xs, c_user, datr.")
                    .font(type_::LABEL)
                    .color(t.text_secondary)
                    .wrap(),
            )
            .child(
                el().key(format!("{}-cookie-shell", platform.as_str()))
                    .w_full()
                    .h(38.0)
                    .px(space::S3)
                    .center_y()
                    .radius(radius::MD)
                    .fill(t.bg)
                    .border(1.0, t.card_border)
                    .child(
                        text_input(&s.auth_input, type_::BODY)
                            .key(format!("{}-cookie-input", platform.as_str()))
                            .w_full()
                            .single_line()
                            .secure()
                            .label("Cookie header, cookies.txt, JSON or cURL")
                            .color(t.text)
                            .on_edit(|s: &mut Ui| &mut s.auth_input)
                            .on_submit(|s: &mut Ui, _tx| submit_auth(s)),
                    ),
            )
            .child(meta_submit_button(platform, "Use cookies", t, state != AuthState::Submitting))
            .child(meta_toggle_button("Use password instead", t));
    } else if state != AuthState::Connected {
        panel = panel
            .child(
                el().key(format!("{}-user-shell", platform.as_str()))
                    .w_full()
                    .h(38.0)
                    .px(space::S3)
                    .center_y()
                    .radius(radius::MD)
                    .fill(t.bg)
                    .border(1.0, t.card_border)
                    .child(
                        text_input(&s.auth_user, type_::BODY)
                            .key(format!("{}-user-input", platform.as_str()))
                            .w_full()
                            .single_line()
                            .label("Username or email")
                            .color(t.text)
                            .on_edit(|s: &mut Ui| &mut s.auth_user)
                            .on_submit(|s: &mut Ui, _tx| submit_auth(s)),
                    ),
            )
            .child(
                el().key(format!("{}-password-shell", platform.as_str()))
                    .w_full()
                    .h(38.0)
                    .px(space::S3)
                    .center_y()
                    .radius(radius::MD)
                    .fill(t.bg)
                    .border(1.0, t.card_border)
                    .child(
                        text_input(&s.auth_input, type_::BODY)
                            .key(format!("{}-password-input", platform.as_str()))
                            .w_full()
                            .single_line()
                            .secure()
                            .label("Password")
                            .color(t.text)
                            .on_edit(|s: &mut Ui| &mut s.auth_input)
                            .on_submit(|s: &mut Ui, _tx| submit_auth(s)),
                    ),
            )
            .child(meta_submit_button(
                platform,
                "Sign in",
                t,
                provider_sidecar::meta_start_allowed(state),
            ))
            .child(meta_toggle_button("Use cookies instead", t));
    }
    col()
        .key("chat")
        .h_full()
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .fill(t.bg.alpha(0.25))
        .child(
            row()
                .key("auth-header")
                .w_full()
                .h(58.0)
                .px(16.0)
                .center_y()
                .fill(t.card.alpha(0.4))
                .child(text(label).font(type_::TITLE).color(t.text)),
        )
        .child(el().w_full().h(1.0).fill(t.separator))
        .child(col().w_full().grow(1.0).center().child(panel))
}

fn meta_submit_button(platform: Platform, label: &'static str, t: Theme, enabled: bool) -> El {
    let mut button = row()
        .key(format!("{}-auth-submit", platform.as_str()))
        .role("button")
        .label(label)
        .h(38.0)
        .center()
        .radius(radius::MD)
        .fill(if enabled {
            tok::accent(0, true)
        } else {
            t.control_off
        });
    if enabled {
        button = button.hover(t.hover).on_press(submit_auth);
    }
    button.child(text(label).font(type_::LABEL).color(if enabled {
        rune::Color::WHITE
    } else {
        t.text_secondary
    }))
}

fn meta_toggle_button(label: &'static str, t: Theme) -> El {
    row()
        .key("meta-auth-toggle")
        .role("button")
        .label(label)
        .h(30.0)
        .center()
        .radius(radius::MD)
        .fill(t.card)
        .hover(t.hover)
        .on_press(|s: &mut Ui| {
            s.auth_cookie_mode = !s.auth_cookie_mode;
            s.auth_detail = None;
            s.auth_input.text.clear();
            s.auth_input.set_caret(0);
        })
        .child(text(label).font(type_::LABEL).color(t.text_secondary))
}

fn slack_auth_area(s: &Ui, t: Theme) -> El {
    let state = s.app.auth_state(Platform::Slack);
    let (title, hint) = match state {
        AuthState::Error => (
            "Slack sign-in error",
            s.auth_error
                .as_deref()
                .unwrap_or("Slack could not sign in. Try again."),
        ),
        AuthState::Disconnected => (
            "Sign in to Slack",
            s.slack_auth_detail.as_deref().unwrap_or(
                "One click. ChatMux opens your browser, then returns here with your token.",
            ),
        ),
        _ => (
            "Slack",
            s.slack_auth_detail
                .as_deref()
                .unwrap_or("Waiting for Slack."),
        ),
    };
    col()
        .key("chat")
        .h_full()
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .fill(t.bg.alpha(0.25))
        .child(
            row()
                .key("auth-header")
                .w_full()
                .h(58.0)
                .px(16.0)
                .center_y()
                .fill(t.card.alpha(0.4))
                .child(text("Slack").font(type_::TITLE).color(t.text)),
        )
        .child(el().w_full().h(1.0).fill(t.separator))
        .child(
            col().w_full().grow(1.0).center().child(
                col()
                    .key("slack-auth-panel")
                    .w(440.0)
                    .padding(16.0)
                    .gap(space::S3)
                    .radius(radius::LG)
                    .fill(t.card)
                    .border(1.0, t.card_border)
                    .child(text(title.to_owned()).font(type_::TITLE).color(t.text))
                    .child(
                        text(hint.to_owned())
                            .font(type_::LABEL)
                            .color(t.text_secondary)
                            .wrap(),
                    )
                    .child(
                        row()
                            .key("slack-auth-sign-in")
                            .role("button")
                            .label("Sign in with Slack")
                            .h(38.0)
                            .center()
                            .radius(radius::MD)
                            .fill(tok::accent(0, true))
                            .hover(t.hover)
                            .on_press(sign_in_slack)
                            .child(
                                text("Sign in with Slack")
                                    .font(type_::LABEL)
                                    .color(rune::Color::WHITE),
                            ),
                    ),
            ),
        )
}

fn qr_grid(code: &QrCode) -> El {
    let size = code.size();
    let mut grid = col()
        .key("wa-qr")
        .gap(0.0)
        .padding(10.0)
        .radius(radius::MD)
        .fill(rune::Color::WHITE);
    for y in 0..size {
        let mut line = row().gap(0.0);
        for x in 0..size {
            let dark = code.get_module(x, y);
            line = line.child(el().size(4.0, 4.0).fill(if dark {
                rune::Color::BLACK
            } else {
                rune::Color::WHITE
            }));
        }
        grid = grid.child(line);
    }
    grid
}

fn telegram_auth_area(s: &Ui, t: Theme) -> El {
    let state = s.app.auth_state(Platform::Telegram);
    let (title, hint) = auth_copy(state);
    let hint = if state == AuthState::Error {
        s.auth_error.as_deref().unwrap_or(hint)
    } else {
        hint
    };
    let field = auth_field_label(state);
    col()
        .key("chat")
        .h_full()
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .fill(t.bg.alpha(0.25))
        .child(
            row()
                .key("auth-header")
                .w_full()
                .h(58.0)
                .px(16.0)
                .center_y()
                .fill(t.card.alpha(0.4))
                .child(text("Telegram").font(type_::TITLE).color(t.text)),
        )
        .child(el().w_full().h(1.0).fill(t.separator))
        .child(
            col().w_full().grow(1.0).center().child(
                col()
                    .key("auth-panel")
                    .w(440.0)
                    .padding(16.0)
                    .gap(space::S3)
                    .radius(radius::LG)
                    .fill(t.card)
                    .border(1.0, t.card_border)
                    .child(text(title.to_owned()).font(type_::TITLE).color(t.text))
                    .child(
                        text(hint.to_owned())
                            .font(type_::LABEL)
                            .color(t.text_secondary)
                            .wrap(),
                    )
                    .child(
                        el().key("auth-input-shell")
                            .w_full()
                            .h(38.0)
                            .px(space::S3)
                            .center_y()
                            .radius(radius::MD)
                            .fill(t.bg)
                            .border(1.0, t.card_border)
                            .child(
                                text_input(&s.auth_input, type_::BODY)
                                    .key("auth-input")
                                    .w_full()
                                    .single_line()
                                    .label(field)
                                    .color(t.text)
                                    .on_edit(|s: &mut Ui| &mut s.auth_input)
                                    .on_submit(|s: &mut Ui, _tx| submit_auth(s)),
                            ),
                    )
                    .child(
                        row()
                            .key("auth-submit")
                            .role("button")
                            .label("Continue")
                            .h(38.0)
                            .center()
                            .radius(radius::MD)
                            .fill(tok::accent(0, true))
                            .hover(t.hover)
                            .on_press(submit_auth)
                            .child(
                                text("Continue")
                                    .font(type_::LABEL)
                                    .color(rune::Color::WHITE),
                            ),
                    ),
            ),
        )
}

fn auth_copy(state: AuthState) -> (&'static str, &'static str) {
    match state {
        AuthState::WaitingForPhone => (
            "Sign in to Telegram",
            "Enter the phone number in international format, e.g. +15551234567.",
        ),
        AuthState::WaitingForCode => (
            "Enter the login code",
            "Telegram sent a code to your other devices or by SMS.",
        ),
        AuthState::WaitingForPassword => (
            "Two-factor password",
            "This account has 2FA enabled. Enter the cloud password.",
        ),
        // Baked builds target end users: never mention api_id/api_hash here.
        AuthState::Error if provider_telegram::has_baked_credentials() => (
            "Telegram sign-in error",
            "Telegram could not sign in. Check your connection, then enter your phone number.",
        ),
        AuthState::Error => (
            "Telegram sign-in error",
            "This build has no Telegram app credentials. The developer sets CHATZ_TG_API_ID and CHATZ_TG_API_HASH when building.",
        ),
        AuthState::Disconnected => (
            "Telegram disconnected",
            "Enter your phone number to reconnect.",
        ),
        AuthState::WaitingForQr
        | AuthState::WaitingForUsername
        | AuthState::Submitting
        | AuthState::Connected => ("Telegram", "Not waiting for auth input."),
        AuthState::WaitingForCookies => ("Instagram", "Paste session cookies."),
    }
}

fn auth_field_label(state: AuthState) -> &'static str {
    match state {
        AuthState::WaitingForPhone | AuthState::Error | AuthState::Disconnected => "Phone",
        AuthState::WaitingForCode => "Login code",
        AuthState::WaitingForPassword => "Password",
        AuthState::WaitingForQr
        | AuthState::WaitingForUsername
        | AuthState::WaitingForCookies
        | AuthState::Submitting
        | AuthState::Connected => "Input",
    }
}

fn chat_area(s: &Ui, t: Theme) -> El {
    if s.active == Platform::WhatsApp
        && s.app.auth_state(Platform::WhatsApp) != AuthState::Connected
    {
        return whatsapp_auth_area(s, t);
    }
    if s.active == Platform::Instagram
        && s.app.auth_state(Platform::Instagram) != AuthState::Connected
    {
        return meta_auth_area(s, t, Platform::Instagram);
    }
    if s.active == Platform::Messenger
        && s.app.auth_state(Platform::Messenger) != AuthState::Connected
    {
        return meta_auth_area(s, t, Platform::Messenger);
    }
    if s.active == Platform::Slack && s.app.auth_state(Platform::Slack) != AuthState::Connected {
        return slack_auth_area(s, t);
    }
    if s.active == Platform::Telegram
        && s.app.auth_state(Platform::Telegram) != AuthState::Connected
    {
        return telegram_auth_area(s, t);
    }
    let selected = s.selected.as_ref().and_then(|(platform, id)| {
        s.app
            .rooms()
            .find(|room| room.platform == *platform && room.id.as_str() == id.as_str())
    });
    let header = match selected {
        Some(room) => row()
            .key("chat-header")
            .w_full()
            .h(58.0)
            .px(16.0)
            .gap(space::S2)
            .center_y()
            .fill(t.card.alpha(0.4))
            .child(
                col()
                    .key("chat-title")
                    .grow(1.0)
                    .shrink()
                    .gap(1.0)
                    .child(text(room.name.clone()).font(type_::TITLE).color(t.text))
                    .child(
                        text(platform_label(room.platform))
                            .font(type_::LABEL)
                            .color(t.text_secondary),
                    ),
            )
            .child(if room.platform == Platform::Slack {
                row()
                    .key("slack-sign-out")
                    .role("button")
                    .label("Sign out")
                    .h(30.0)
                    .px(12.0)
                    .center()
                    .radius(radius::MD)
                    .fill(t.card)
                    .hover(t.hover)
                    .on_press(sign_out_slack)
                    .child(text("Sign out").font(type_::LABEL).color(t.text_secondary))
            } else {
                el()
            }),
        None => row()
            .key("chat-header")
            .w_full()
            .h(58.0)
            .px(16.0)
            .center_y()
            .child(text("Select a room").font(type_::TITLE).color(t.text)),
    };

    let messages: Vec<UnifiedMessage> = selected
        .and_then(|room| s.app.room(room.platform, &room.id))
        .map(|state| state.messages().cloned().collect())
        .unwrap_or_default();

    let room_key = selected.map(|room| (room.platform, room.id.clone()));
    let loading_history = room_key
        .as_ref()
        .is_some_and(|key| s.history_older_in_flight.contains(key));
    let pending_new = selected
        .and_then(|room| s.app.room(room.platform, &room.id))
        .map_or(0, chat_core::RoomState::pending_new);
    let empty = messages.is_empty();
    let message_count = messages.len();
    let row_keys = messages.clone();
    let rows = messages;
    let mut body = col().key("chat-body").w_full().grow(1.0).min_h(0.0);
    if loading_history {
        body = body.child(
            row()
                .key("history-loading")
                .w_full()
                .h(24.0)
                .center()
                .child(
                    text("Loading older messages...")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                ),
        );
    }
    body = body.child(
        col()
            .key("messages-scroll")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec { stick_bottom: true })
            .child(if empty {
                empty_hint("No messages yet", t)
            } else {
                col()
                    .key("messages")
                    .w_full()
                    .px(20.0)
                    .py(16.0)
                    .gap(space::S3)
                    .growth(GrowthSpec::default())
                    .virtual_rows(
                        rows.len(),
                        72.0,
                        move |_s: &Ui, i| {
                            row_keys.get(i).map_or(Cow::Borrowed("msg"), |message| {
                                Cow::Owned(format!("msg-{}", message.id()))
                            })
                        },
                        move |s: &Ui, i| {
                            let Some(message) = rows.get(i) else {
                                return el();
                            };
                            let highlighted =
                                s.highlight.as_ref().is_some_and(|id| id == message.id());
                            message_row(message, highlighted, t)
                        },
                    )
                    // The first visible row is the oldest: reaching it asks
                    // `poll` to page SQLite, off the render path.
                    .on_visible_rows(move |s: &mut Ui, range| {
                        let Some(selected) = s.selected.clone() else {
                            return false;
                        };
                        if range.start == 0 && !s.history_older_in_flight.contains(&selected) {
                            s.history_wanted = Some(selected.clone());
                            return true;
                        }
                        if range.end >= message_count
                            && !s.history_newer_in_flight.contains(&selected)
                            && s.app
                                .room(selected.0, &selected.1)
                                .is_some_and(|state| state.window_state() == WindowState::Shifted)
                        {
                            s.history_next_wanted = Some(selected);
                            return true;
                        }
                        false
                    })
            }),
    );
    if pending_new > 0 {
        body = body.child(
            row()
                .key("new-messages-pill")
                .role("button")
                .label(format!("{pending_new} new messages"))
                .w_full()
                .h(30.0)
                .center()
                .fill(tok::accent(0, true))
                .hover(t.hover)
                .on_press_tx(move |s: &mut Ui, tx| {
                    jump_to_latest(s);
                    tx.scroll_to_bottom("messages-scroll");
                })
                .child(
                    text(format!("{pending_new} new messages ↓"))
                        .font(type_::LABEL)
                        .color(rune::Color::WHITE),
                ),
        );
    }
    body = body.child(
        row()
            .key("composer-bar")
            .w_full()
            .px(16.0)
            .py(space::S3)
            .gap(space::S2)
            .center_y()
            .fill(t.card.alpha(0.5))
            .child(
                el().key("composer-shell")
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .h(36.0)
                    .px(space::S3)
                    .center_y()
                    .radius(radius::MD)
                    .fill(t.card)
                    .border(1.0, t.card_border)
                    .child(
                        text_input(&s.composer, type_::BODY)
                            .key("composer")
                            .w_full()
                            .single_line()
                            .label("Message")
                            .color(t.text)
                            .on_edit(|s: &mut Ui| &mut s.composer)
                            .on_submit(|s: &mut Ui, _tx| send_from_composer(s)),
                    ),
            )
            .child(
                row()
                    .key("send")
                    .role("button")
                    .label("Send")
                    .h(36.0)
                    .px(16.0)
                    .center()
                    .radius(radius::MD)
                    .fill(tok::accent(0, true))
                    .hover(t.hover)
                    .on_press(send_from_composer)
                    .child(text("Send").font(type_::LABEL).color(rune::Color::WHITE)),
            ),
    );

    col()
        .key("chat")
        .h_full()
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .fill(t.bg.alpha(0.25))
        .child(header)
        .child(el().w_full().h(1.0).fill(t.separator))
        .child(body)
}

fn message_row(message: &UnifiedMessage, highlighted: bool, t: Theme) -> El {
    let from_me = message.is_from_me();
    let fill = if highlighted {
        tok::accent(3, true).alpha(0.30)
    } else if from_me {
        tok::accent(0, true).alpha(0.22)
    } else {
        t.card
    };
    let mut bubble = col()
        .key(format!("msg-{}", message.id()))
        .padding(space::S3)
        .radius(radius::MD)
        .gap(2.0)
        .fill(fill)
        .border(
            if highlighted { 2.0 } else { 1.0 },
            if highlighted {
                tok::accent(3, true)
            } else {
                t.card_border
            },
        )
        .child(
            text(content_text(message.content()))
                .font(type_::BODY)
                .color(t.text)
                .wrap(),
        );
    // Delivery status belongs to outbound messages only; incoming bubbles show
    // none.
    if from_me {
        bubble = bubble.child(
            text(format!("you - {}", status_label(message.status())))
                .font(TextStyle::new(10.0, 450.0))
                .color(t.text_secondary),
        );
    }

    let mut line = row().w_full().gap(space::S2);
    if from_me {
        line = line.child(el().grow(1.0)).child(bubble);
    } else {
        line = line.child(bubble).child(el().grow(1.0));
    }
    line.motion(motion::SNAPPY)
}

fn empty_hint(label: &str, t: Theme) -> El {
    el().key("empty").w_full().h(80.0).center().child(
        text(label.to_owned())
            .font(type_::BODY)
            .color(t.text_secondary),
    )
}

fn send_from_composer(s: &mut Ui) {
    let body = s.composer.text.trim().to_owned();
    if body.is_empty() {
        return;
    }
    let Some((platform, room_id)) = s.selected.clone() else {
        return;
    };
    let sent = if platform == Platform::Telegram {
        let Some(telegram) = s.telegram.as_ref() else {
            return;
        };
        // L4: obtain the capability from AppState; sending is impossible
        // unless Telegram is currently Connected.
        let Some(token) = s.app.connected::<TelegramMark>(Platform::Telegram) else {
            return;
        };
        telegram.send_text(&token, &room_id, &body).is_ok()
    } else if platform == Platform::WhatsApp {
        let Some(whatsapp) = s.whatsapp.as_ref() else {
            return;
        };
        // L4: the same ConnectedToken gate covers the sidecar provider.
        let Some(token) = s.app.connected::<WhatsAppMark>(Platform::WhatsApp) else {
            return;
        };
        whatsapp.send_text(&token, &room_id, &body).is_ok()
    } else if platform == Platform::Instagram {
        let Some(instagram) = s.instagram.as_ref() else {
            return;
        };
        // L4: Instagram sends through the same capability token.
        let Some(token) = s.app.connected::<InstagramMark>(Platform::Instagram) else {
            return;
        };
        instagram.send_text(&token, &room_id, &body).is_ok()
    } else if platform == Platform::Messenger {
        let Some(messenger) = s.messenger.as_ref() else {
            return;
        };
        // L4: Messenger sends through the same capability token.
        let Some(token) = s.app.connected::<MessengerMark>(Platform::Messenger) else {
            return;
        };
        messenger.send_text(&token, &room_id, &body).is_ok()
    } else if platform == Platform::Slack
        && let Some(slack) = s.slack.as_ref()
    {
        // L4: Slack sends through the same capability token.
        let Some(token) = s.app.connected::<SlackMark>(Platform::Slack) else {
            return;
        };
        slack.send_text(&token, &room_id, &body).is_ok()
    } else {
        let command = UiCommand::SendText {
            platform,
            room_id,
            text: body,
        };
        // Bounded channel full: drop the keystroke rather than block the UI thread.
        // ponytail: 256 deep is already plenty ahead; add a retry queue only if
        // users can outrun the provider.
        s.commands.try_send(command).is_ok()
    };
    if sent {
        s.composer.text.clear();
        s.composer.set_caret(0);
    }
}

fn submit_auth(s: &mut Ui) {
    let mut body = s.auth_input.text.trim().to_owned();
    if body.is_empty() {
        return;
    }
    if matches!(s.active, Platform::Instagram | Platform::Messenger) {
        let platform = s.active;
        let state = s.app.auth_state(platform);
        // In-flight login/challenge states reject a new login_start. Code and
        // cookie submits are separate actions and stay allowed.
        if !matches!(
            state,
            AuthState::WaitingForCode | AuthState::WaitingForCookies
        ) && !provider_sidecar::meta_start_allowed(state)
        {
            return;
        }
        if let Some(until) = s.meta_cooldown.get(&platform).copied()
            && !provider_sidecar::meta_retry_allowed(now_ms(), until)
        {
            let seconds = until.saturating_sub(now_ms()).saturating_add(999) / 1000;
            s.auth_detail = Some(format!("rate_limited:{seconds}"));
            return;
        }
        if platform == Platform::Instagram && s.instagram.is_none() {
            ensure_instagram(s);
        }
        if platform == Platform::Messenger && s.messenger.is_none() {
            ensure_messenger(s);
        }
        let unsupported = state == AuthState::Error
            && s.auth_detail
                .as_deref()
                .is_some_and(|detail| detail == "unsupported");
        let cookie_mode =
            s.auth_cookie_mode || state == AuthState::WaitingForCookies || unsupported;
        let outcome = match (platform, state) {
            (Platform::Instagram, AuthState::WaitingForCode) => s
                .instagram
                .as_ref()
                .map(|provider| provider.login_code(&body)),
            (Platform::Messenger, AuthState::WaitingForCode) => s
                .messenger
                .as_ref()
                .map(|provider| provider.login_code(&body)),
            (Platform::Instagram, _) if cookie_mode => s
                .instagram
                .as_ref()
                .map(|provider| provider.login_cookies(&body)),
            (Platform::Messenger, _) if cookie_mode => s
                .messenger
                .as_ref()
                .map(|provider| provider.login_cookies(&body)),
            (Platform::Instagram, _) => {
                let username = s.auth_user.text.trim().to_owned();
                s.instagram
                    .as_ref()
                    .map(|provider| provider.login_start(&username, &body))
            }
            (Platform::Messenger, _) => {
                let username = s.auth_user.text.trim().to_owned();
                s.messenger
                    .as_ref()
                    .map(|provider| provider.login_start(&username, &body))
            }
            (_, _) => None,
        };
        if let Some(Err(error)) = outcome {
            send_auth_error(s, platform, &error.to_string());
        }
        body.zeroize();
        s.auth_input.text.clear();
        s.auth_input.set_caret(0);
        s.auth_user.text.clear();
        s.auth_user.set_caret(0);
        s.auth_detail = None;
        return;
    }
    if s.telegram.is_none() {
        return;
    }
    let input = match s.app.auth_state(Platform::Telegram) {
        AuthState::WaitingForPhone | AuthState::Error => AuthInput::Phone(body),
        AuthState::WaitingForCode => AuthInput::Code(body),
        AuthState::WaitingForPassword => AuthInput::Password(body),
        AuthState::Disconnected
        | AuthState::WaitingForQr
        | AuthState::WaitingForUsername
        | AuthState::WaitingForCookies
        | AuthState::Submitting
        | AuthState::Connected => return,
    };
    // One mutation path: next_auth lives in chat-core and mirrors the Bend law.
    s.app.reduce(AppAction::AuthInput {
        platform: Platform::Telegram,
        input: input.clone(),
    });
    if let Some(telegram) = s.telegram.as_ref() {
        let _ = telegram.send_auth_input(input);
    }
    s.auth_input.text.clear();
    s.auth_input.set_caret(0);
}

// ---------------------------------------------------------------------------
// Small display helpers
// ---------------------------------------------------------------------------

fn platform_label(platform: Platform) -> &'static str {
    match platform {
        Platform::Telegram => "Telegram",
        Platform::WhatsApp => "WhatsApp",
        Platform::Instagram => "Instagram",
        Platform::Messenger => "Messenger",
        Platform::Slack => "Slack",
    }
}

fn auth_color(state: AuthState, t: Theme) -> rune::Color {
    match state {
        AuthState::Connected => tok::accent(4, true),
        AuthState::WaitingForQr
        | AuthState::WaitingForPhone
        | AuthState::WaitingForUsername
        | AuthState::WaitingForCode
        | AuthState::WaitingForPassword
        | AuthState::WaitingForCookies
        | AuthState::Submitting => tok::accent(3, true),
        AuthState::Error => tok::accent(2, true),
        AuthState::Disconnected => t.control_off,
    }
}

fn status_label(status: MessageStatus) -> &'static str {
    match status {
        MessageStatus::Sending => "sending",
        MessageStatus::Sent => "sent",
        MessageStatus::Delivered => "delivered",
        MessageStatus::Read => "read",
        MessageStatus::Failed => "failed",
    }
}

fn content_text(content: &MessageContent) -> String {
    match content {
        MessageContent::Text(body) => body.clone(),
        MessageContent::Image { .. } => "[image]".to_owned(),
        MessageContent::File { name } => format!("[file {name}]"),
        MessageContent::Unsupported => "[unsupported]".to_owned(),
    }
}
