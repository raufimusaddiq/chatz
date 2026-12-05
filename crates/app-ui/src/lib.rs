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
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chat_core::{
    AppAction, AppState, AuthInput, AuthState, ChatProvider, MessageContent, MessageId,
    MessageStatus, Platform, ProviderEvent, Room, RoomId, Store, UnifiedMessage,
};
use provider_sidecar::{SidecarConfig, WhatsAppMark, WhatsAppProvider};
use provider_telegram::{TelegramCommand, TelegramConfig, TelegramMark, TelegramProvider};
use qrcodegen::{QrCode, QrCodeEcc};
use rune::tok::{self, Theme, motion, radius, space, type_};
use rune::{
    AppSpec, Cx, El, GrowthSpec, ScrollSpec, SystemMaterial, TextEdit, TextStyle, Tx, Waker, col,
    el, row, text, text_input,
};
use tokio::sync::mpsc;

/// Bounded provider -> UI channel (BLUEPRINT 7D: no unbounded channels).
const CHANNEL_CAPACITY: usize = 256;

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

#[derive(Debug)]
struct Ui {
    app: AppState,
    composer: TextEdit,
    auth_input: TextEdit,
    events: mpsc::Receiver<ProviderEvent>,
    events_tx: mpsc::Sender<ProviderEvent>,
    commands: mpsc::Sender<UiCommand>,
    telegram: Option<TelegramProvider>,
    whatsapp: Option<WhatsAppProvider>,
    /// Latest QR payload from the WhatsApp sidecar (AuthChanged detail).
    wa_qr: Option<String>,
    store: Option<Store>,
    /// Last persistence failure, rendered as a visible notice.
    store_error: Option<String>,
    /// Last auth failure text from the provider, shown in the auth panel.
    auth_error: Option<String>,
    active: Platform,
    selected: Option<(Platform, RoomId)>,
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
pub fn run() {
    rune::App::new(app_spec()).run();
}

/// The same layout with no window: seeded state only, no providers, no store.
/// Renders the main view in `examples/ui_smoke.rs`.
pub fn headless_spec() -> AppSpec<Ui> {
    AppSpec::new("ChatMux", (1280.0, 800.0), headless_init, view)
}

fn headless_init() -> Ui {
    let (events_tx, events) = mpsc::channel::<ProviderEvent>(CHANNEL_CAPACITY);
    let (commands, _command_rx) = mpsc::channel::<UiCommand>(CHANNEL_CAPACITY);
    let app = seed_state();
    let selected = first_room(&app, Platform::Telegram);
    Ui {
        app,
        composer: TextEdit::new(""),
        auth_input: TextEdit::new(""),
        events,
        events_tx,
        commands,
        telegram: None,
        whatsapp: None,
        wa_qr: None,
        store: None,
        store_error: None,
        auth_error: None,
        active: Platform::Telegram,
        selected,
    }
}

#[derive(Debug)]
pub struct Ui {

fn setup(_s: &mut Ui, waker: Waker) {
    let _ = WAKER.set(waker);
}

/// Drains provider events and applies them through the single reducer. Runs
/// between frames, never inside `view`.
fn poll(s: &mut Ui, _now: f64, _tx: &mut Tx) -> bool {
    let mut changed = false;
    while let Ok(event) = s.events.try_recv() {
        // Real-time provider events are persisted before the reducer sees them,
        // so SQLite and RAM apply the same idempotent upsert. A failure must be
        // visible: never discard it and never log message bodies.
        if let ProviderEvent::MessageReceived { message } = &event
            && let Some(store) = s.store.as_ref()
            && let Err(error) = store.upsert_message(message)
        {
            let text = format!("store upsert failed: {error}");
            eprintln!("chatmux: {text}");
            s.store_error = Some(text);
        }
        if let ProviderEvent::AuthChanged {
            state: AuthState::Error,
            detail: Some(text),
            ..
        } = &event
        {
            s.auth_error = Some(text.clone());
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
        s.app.reduce(event);
        changed = true;
    }
    changed
}

fn init() -> Ui {
    let (event_tx, event_rx) = mpsc::channel::<ProviderEvent>(CHANNEL_CAPACITY);
    let (command_tx, command_rx) = mpsc::channel::<UiCommand>(CHANNEL_CAPACITY);
    spawn_mock(command_rx, event_tx.clone());
    let (telegram, auth_error) = spawn_telegram(event_tx.clone());
    let app = seed_state();
    let (store, store_error) = match open_store() {
        Ok(store) => (Some(store), None),
        Err(error) => {
            eprintln!("chatmux: {error}");
            (None, Some(error))
        }
    };

    let mut ui = Ui {
        app,
        composer: TextEdit::new(""),
        auth_input: TextEdit::new(""),
        events: event_rx,
        events_tx: event_tx,
        commands: command_tx,
        telegram,
        whatsapp: None,
        wa_qr: None,
        store,
        store_error,
        auth_error,
        active: Platform::Telegram,
        selected: None,
    };
    // The initially shown room counts as opened: clear its badge through reduce.
    if let Some((platform, room_id)) = first_room(&ui.app, Platform::Telegram) {
        open_room(&mut ui, platform, room_id);
    }
    ui
}

/// Opens a room. Every mutation goes through the reducer; the provider is only
/// notified over the bounded command channel.
fn open_room(s: &mut Ui, platform: Platform, room_id: RoomId) {
    if platform == Platform::WhatsApp {
        ensure_whatsapp(s);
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
                    })
                    .await;
                report_wake();
            }
        });
    });
    (Some(provider), None)
}

/// Opens the SQLite store. No silent in-memory fallback: a failure is returned
/// so the UI can show it.
fn open_store() -> Result<Store, String> {
    let dir = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(".chatmux"))
        .join("ChatMux");
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    Store::open(dir.join("chatmux.sqlite"))
        .map_err(|error| format!("cannot open chatmux.sqlite: {error}"))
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
        Platform::Instagram => AuthState::WaitingForQr,
        _ => AuthState::Connected,
    }
}

fn seed_events() -> Vec<ProviderEvent> {
    let mut events = Vec::new();
    for platform in [Platform::WhatsApp, Platform::Instagram, Platform::Slack] {
        events.push(ProviderEvent::AuthChanged {
            platform,
            state: auth_for(platform),
            detail: None,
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
                        if platform == Platform::WhatsApp {
                            ensure_whatsapp(s);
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
    sidebar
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
    let body = if rooms.is_empty() {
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
    let config = match SidecarConfig::resolve() {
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

fn report_whatsapp_error(s: &Ui, text: &str) {
    eprintln!("chatmux: {text}");
    let _ = s.events_tx.try_send(ProviderEvent::AuthChanged {
        platform: Platform::WhatsApp,
        state: AuthState::Error,
        detail: Some(text.to_owned()),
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
        AuthState::WaitingForQr | AuthState::Connected => {
            ("Telegram", "Not waiting for auth input.")
        }
    }
}

fn auth_field_label(state: AuthState) -> &'static str {
    match state {
        AuthState::WaitingForPhone | AuthState::Error | AuthState::Disconnected => "Phone",
        AuthState::WaitingForCode => "Login code",
        AuthState::WaitingForPassword => "Password",
        AuthState::WaitingForQr | AuthState::Connected => "Input",
    }
}

fn chat_area(s: &Ui, t: Theme) -> El {
    if s.active == Platform::WhatsApp
        && s.app.auth_state(Platform::WhatsApp) != AuthState::Connected
    {
        return whatsapp_auth_area(s, t);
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
            ),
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

    let body = col()
        .key("chat-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(
            col()
                .key("messages-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec { stick_bottom: true })
                .child(if messages.is_empty() {
                    empty_hint("No messages yet", t)
                } else {
                    col()
                        .key("messages")
                        .w_full()
                        .px(20.0)
                        .py(16.0)
                        .gap(space::S3)
                        .children(messages.iter().map(|message| message_row(message, t)))
                }),
        )
        .child(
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

fn message_row(message: &UnifiedMessage, t: Theme) -> El {
    let from_me = message.is_from_me();
    let mut bubble = col()
        .key(format!("msg-{}", message.id()))
        .padding(space::S3)
        .radius(radius::MD)
        .gap(2.0)
        .fill(if from_me {
            tok::accent(0, true).alpha(0.22)
        } else {
            t.card
        })
        .border(1.0, t.card_border)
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
    if s.telegram.is_none() {
        return;
    }
    let body = s.auth_input.text.trim().to_owned();
    if body.is_empty() {
        return;
    }
    let input = match s.app.auth_state(Platform::Telegram) {
        AuthState::WaitingForPhone | AuthState::Error => AuthInput::Phone(body),
        AuthState::WaitingForCode => AuthInput::Code(body),
        AuthState::WaitingForPassword => AuthInput::Password(body),
        AuthState::Disconnected | AuthState::WaitingForQr | AuthState::Connected => return,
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
        Platform::Slack => "Slack",
    }
}

fn auth_color(state: AuthState, t: Theme) -> rune::Color {
    match state {
        AuthState::Connected => tok::accent(4, true),
        AuthState::WaitingForQr
        | AuthState::WaitingForPhone
        | AuthState::WaitingForCode
        | AuthState::WaitingForPassword => tok::accent(3, true),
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
